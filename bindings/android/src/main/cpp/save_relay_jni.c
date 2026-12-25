#include <jni.h>
#include <limits.h>
#include <pthread.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include "save_relay.h"

/*
 * Host lifetime (#310). Rust keeps the `user_data` of the host it was last initialised with for
 * as long as any call uses it, and a game-file download calls back into the app for minutes or
 * hours. So the callbacks never read a process-wide global ref: they get a `HostRef` as
 * `user_data`, and the Java object it names is released only under the write lock, which waits
 * for the callbacks that are just taking their reference (the read lock is held only for that,
 * never across the Java call, so a slow request cannot stall init or close) and makes later
 * callbacks fail cleanly (a retryable network error) instead of touching a deleted reference.
 *
 *   - nativeInit builds a new HostRef and hands it to save_relay_init. The library refuses
 *     (error code "busy") to replace the host while a download runs; then the new HostRef is
 *     dropped and the running download keeps the one it started with.
 *   - nativeShutdown releases the current HostRef's Java object (after waiting for callbacks).
 *   - A HostRef's struct itself is never freed: a previous host may still be referenced from
 *     Rust by a short call, and it is a few words per init.
 *
 * UTF-8 marshaling (#779). JNI's `NewStringUTF` and `GetStringUTFChars` use Modified UTF-8,
 * which encodes supplementary characters (4-byte UTF-8, such as emoji in a device or place name)
 * as 6-byte surrogate pairs and `U+0000` as `0xC0 0x80`. Strings cross JNI here exclusively as
 * standard UTF-8 `jbyteArray` values (`encodeToByteArray` / `decodeToString` in `SaveRelay.kt`),
 * with embedded NUL bytes rejected in C before calling `save_relay_*`.
 */
typedef struct HostRef {
  jobject host; /* global ref to JniHostBridge; NULL once released */
  jmethodID credential_get;
  jmethodID credential_set;
  jmethodID credential_delete;
  jmethodID http;
} HostRef;

typedef struct JniLine {
  char *text;
  int from_rust;
} JniLine;

typedef struct Utf8Arg {
  char *text;
  size_t len;
  int status;
} Utf8Arg;

static JavaVM *g_vm = NULL;
static HostRef *g_current = NULL;
static pthread_rwlock_t g_lock = PTHREAD_RWLOCK_INITIALIZER;
/* Serialises nativeInit (the library's install and our swap of g_current) and nativeShutdown, so
 * the order this file's bookkeeping sees is the order the library installed hosts in. Taken
 * before g_lock; never held by a callback. */
static pthread_mutex_t g_init_lock = PTHREAD_MUTEX_INITIALIZER;

/* Zero `len` bytes through a volatile pointer so the compiler cannot elide the wipe before `free`
 * (K8, #779). */
static void wipe_bytes(void *ptr, size_t len) {
  if (ptr == NULL || len == 0) {
    return;
  }
  volatile uint8_t *p = (volatile uint8_t *)ptr;
  for (size_t i = 0; i < len; i++) {
    p[i] = 0;
  }
}

static void wipe_and_free(char *ptr, size_t len) {
  if (ptr != NULL) {
    wipe_bytes(ptr, len);
    free(ptr);
  }
}

/* Zero a jbyteArray allocated by this shim before releasing its local reference (K8). */
static void wipe_jbyte_array(JNIEnv *env, jbyteArray arr) {
  if (arr == NULL) {
    return;
  }
  jsize total = (*env)->GetArrayLength(env, arr);
  if ((*env)->ExceptionCheck(env) || total <= 0) {
    (*env)->ExceptionClear(env);
    return;
  }
  jbyte zeros[256];
  memset(zeros, 0, sizeof(zeros));
  jsize offset = 0;
  while (offset < total) {
    jsize chunk = total - offset;
    if (chunk > (jsize)sizeof(zeros)) {
      chunk = (jsize)sizeof(zeros);
    }
    (*env)->SetByteArrayRegion(env, arr, offset, chunk, zeros);
    if ((*env)->ExceptionCheck(env)) {
      (*env)->ExceptionClear(env);
      return;
    }
    offset += chunk;
  }
}

/* Copy a NUL-terminated UTF-8 C string into a newly allocated `jbyteArray`, clearing any JNI
 * exception and returning NULL on failure (safe inside callbacks called from Rust). */
static jbyteArray bytes_from_cstr(JNIEnv *env, const char *s) {
  if (s == NULL) {
    return NULL;
  }
  size_t len = strlen(s);
  if (len > (size_t)INT32_MAX) {
    return NULL;
  }
  jbyteArray out = (*env)->NewByteArray(env, (jsize)len);
  if (out == NULL) {
    (*env)->ExceptionClear(env);
    return NULL;
  }
  if (len > 0) {
    (*env)->SetByteArrayRegion(env, out, 0, (jsize)len, (const jbyte *)s);
    if ((*env)->ExceptionCheck(env)) {
      (*env)->ExceptionClear(env);
      (*env)->DeleteLocalRef(env, out);
      return NULL;
    }
  }
  return out;
}

/* Copy a standard UTF-8 `jbyteArray` into a NUL-terminated heap string.
 * Returns:
 *   1 on success (`*out` is NULL when `arr == NULL`, otherwise NUL-terminated of `*out_len` bytes)
 *  -1 when `arr` contains an embedded NUL byte (`*out` is NULL)
 *   0 on allocation or JNI failure (`*out` is NULL)
 */
static int utf8_cstr_from_bytes(JNIEnv *env, jbyteArray arr, char **out,
                                size_t *out_len) {
  *out = NULL;
  *out_len = 0;
  if (arr == NULL) {
    return 1;
  }
  jsize jlen = (*env)->GetArrayLength(env, arr);
  if ((*env)->ExceptionCheck(env) || jlen < 0) {
    (*env)->ExceptionClear(env);
    return 0;
  }
  size_t len = (size_t)jlen;
  char *buf = (char *)malloc(len + 1);
  if (buf == NULL) {
    return 0;
  }
  if (len > 0) {
    (*env)->GetByteArrayRegion(env, arr, 0, jlen, (jbyte *)buf);
    if ((*env)->ExceptionCheck(env)) {
      (*env)->ExceptionClear(env);
      wipe_and_free(buf, len);
      return 0;
    }
    if (memchr(buf, '\0', len) != NULL) {
      wipe_and_free(buf, len);
      return -1;
    }
  }
  buf[len] = '\0';
  *out = buf;
  *out_len = len;
  return 1;
}

static Utf8Arg enter_utf8(JNIEnv *env, jbyteArray arr) {
  Utf8Arg arg = {NULL, 0, 0};
  arg.status = utf8_cstr_from_bytes(env, arr, &arg.text, &arg.len);
  return arg;
}

static void leave_utf8(Utf8Arg *arg) {
  if (arg != NULL && arg->text != NULL) {
    wipe_and_free(arg->text, arg->len);
    arg->text = NULL;
    arg->len = 0;
  }
}

static jlong wrap_rust_line(char *line) {
  if (line == NULL) {
    return 0;
  }
  JniLine *box = (JniLine *)malloc(sizeof(JniLine));
  if (box == NULL) {
    wipe_bytes(line, strlen(line));
    save_relay_free(line);
    return 0;
  }
  box->text = line;
  box->from_rust = 1;
  return (jlong)(intptr_t)box;
}

static jlong wrap_c_error(const char *command, const char *message) {
  const int with_class = strncmp(command, "game-files", 10) == 0;
  const char *prefix = "{\"ok\":false,\"command\":\"";
  const char *mid = "\",\"error\":{\"code\":\"usage\",\"message\":\"";
  const char *suffix = with_class ? "\",\"class\":\"fatal\"}}" : "\"}}";
  size_t prefix_len = strlen(prefix);
  size_t cmd_len = strlen(command);
  size_t mid_len = strlen(mid);
  size_t msg_len = strlen(message);
  size_t suffix_len = strlen(suffix);
  size_t total = prefix_len + cmd_len + mid_len + msg_len + suffix_len;

  char *text = (char *)malloc(total + 1);
  if (text == NULL) {
    return 0;
  }
  size_t pos = 0;
  memcpy(text + pos, prefix, prefix_len);
  pos += prefix_len;
  memcpy(text + pos, command, cmd_len);
  pos += cmd_len;
  memcpy(text + pos, mid, mid_len);
  pos += mid_len;
  memcpy(text + pos, message, msg_len);
  pos += msg_len;
  memcpy(text + pos, suffix, suffix_len + 1);

  JniLine *box = (JniLine *)malloc(sizeof(JniLine));
  if (box == NULL) {
    wipe_and_free(text, total);
    return 0;
  }
  box->text = text;
  box->from_rust = 0;
  return (jlong)(intptr_t)box;
}

static int args_ok(const char *command, const Utf8Arg *args, size_t count,
                   jlong *error_out) {
  for (size_t i = 0; i < count; i++) {
    if (args[i].status < 0) {
      *error_out = wrap_c_error(command, "string argument contains a NUL byte");
      return 0;
    }
  }
  for (size_t i = 0; i < count; i++) {
    if (args[i].status == 0) {
      *error_out = wrap_c_error(command, "out of memory");
      return 0;
    }
  }
  return 1;
}

/* A local reference to the host's Java object, or NULL once it was released. The read lock is
 * held only while the reference is taken, never across the Java call: a slow request must not
 * make nativeShutdown or nativeInit (write lock) wait for the network. The local reference keeps
 * the object alive for the call even if the global one is deleted meanwhile. */
static jobject host_object(JNIEnv *env, HostRef *ref) {
  jobject object = NULL;
  pthread_rwlock_rdlock(&g_lock);
  if (ref->host != NULL) {
    object = (*env)->NewLocalRef(env, ref->host);
  }
  pthread_rwlock_unlock(&g_lock);
  return object;
}

static JNIEnv *get_env(int *attached) {
  JNIEnv *env = NULL;
  *attached = 0;
  if (g_vm == NULL) {
    return NULL;
  }
  jint status = (*g_vm)->GetEnv(g_vm, (void **)&env, JNI_VERSION_1_6);
  if (status == JNI_EDETACHED) {
    /* The NDK's jni.h takes JNIEnv ** here; the desktop JDK's takes void ** (#414). */
#ifdef __ANDROID__
    if ((*g_vm)->AttachCurrentThread(g_vm, &env, NULL) != JNI_OK) {
#else
    if ((*g_vm)->AttachCurrentThread(g_vm, (void **)&env, NULL) != JNI_OK) {
#endif
      return NULL;
    }
    *attached = 1;
  } else if (status != JNI_OK) {
    return NULL;
  }
  return env;
}

static void release_env(int attached) {
  if (attached && g_vm != NULL) {
    (*g_vm)->DetachCurrentThread(g_vm);
  }
}

static int host_credential_get(void *user_data, const char *account,
                               uint8_t *buf, size_t cap, size_t *len) {
  int attached = 0;
  int result = 2;
  HostRef *ref = (HostRef *)user_data;
  JNIEnv *env = ref == NULL ? NULL : get_env(&attached);
  jobject target = env == NULL ? NULL : host_object(env, ref);
  if (target != NULL && (account == NULL || buf == NULL || len == NULL)) {
    (*env)->DeleteLocalRef(env, target);
    target = NULL;
  }
  if (target == NULL) {
    release_env(attached);
    return 2;
  }
  jbyteArray jaccount = bytes_from_cstr(env, account);
  if (jaccount != NULL) {
    jbyteArray secret = (jbyteArray)(*env)->CallObjectMethod(
        env, target, ref->credential_get, jaccount);
    if ((*env)->ExceptionCheck(env)) {
      (*env)->ExceptionClear(env);
    } else if (secret == NULL) {
      result = 1;
    } else {
      jsize size = (*env)->GetArrayLength(env, secret);
      if (size >= 0 && (size_t)size <= cap) {
        (*env)->GetByteArrayRegion(env, secret, 0, size, (jbyte *)buf);
        if ((*env)->ExceptionCheck(env)) {
          (*env)->ExceptionClear(env);
        } else {
          *len = (size_t)size;
          result = 0;
        }
      }
      (*env)->DeleteLocalRef(env, secret);
    }
    (*env)->DeleteLocalRef(env, jaccount);
  }
  (*env)->DeleteLocalRef(env, target);
  release_env(attached);
  return result;
}

static int host_credential_set(void *user_data, const char *account,
                               const char *secret) {
  int attached = 0;
  int result = 2;
  HostRef *ref = (HostRef *)user_data;
  JNIEnv *env = ref == NULL ? NULL : get_env(&attached);
  jobject target = env == NULL ? NULL : host_object(env, ref);
  if (target != NULL && (account == NULL || secret == NULL)) {
    (*env)->DeleteLocalRef(env, target);
    target = NULL;
  }
  if (target == NULL) {
    release_env(attached);
    return 2;
  }
  jbyteArray jaccount = bytes_from_cstr(env, account);
  jbyteArray jsecret = bytes_from_cstr(env, secret);
  if (jaccount != NULL && jsecret != NULL) {
    jboolean ok = (*env)->CallBooleanMethod(env, target, ref->credential_set,
                                            jaccount, jsecret);
    if ((*env)->ExceptionCheck(env)) {
      (*env)->ExceptionClear(env);
    } else {
      result = ok ? 0 : 2;
    }
  }
  if (jaccount != NULL) {
    (*env)->DeleteLocalRef(env, jaccount);
  }
  if (jsecret != NULL) {
    wipe_jbyte_array(env, jsecret);
    (*env)->DeleteLocalRef(env, jsecret);
  }
  (*env)->DeleteLocalRef(env, target);
  release_env(attached);
  return result;
}

static int host_credential_delete(void *user_data, const char *account) {
  int attached = 0;
  int result = 2;
  HostRef *ref = (HostRef *)user_data;
  JNIEnv *env = ref == NULL ? NULL : get_env(&attached);
  jobject target = env == NULL ? NULL : host_object(env, ref);
  if (target != NULL && account == NULL) {
    (*env)->DeleteLocalRef(env, target);
    target = NULL;
  }
  if (target == NULL) {
    release_env(attached);
    return 2;
  }
  jbyteArray jaccount = bytes_from_cstr(env, account);
  if (jaccount != NULL) {
    jboolean ok = (*env)->CallBooleanMethod(env, target,
                                            ref->credential_delete, jaccount);
    if ((*env)->ExceptionCheck(env)) {
      (*env)->ExceptionClear(env);
    } else {
      result = ok ? 0 : 2;
    }
    (*env)->DeleteLocalRef(env, jaccount);
  }
  (*env)->DeleteLocalRef(env, target);
  release_env(attached);
  return result;
}

static int host_http(void *user_data, const SaveRelayHttpRequest *request,
                     SaveRelayHttpSink *sink) {
  if (request == NULL || sink == NULL) {
    return 2;
  }
  int attached = 0;
  int result = 1;
  HostRef *ref = (HostRef *)user_data;
  JNIEnv *env = ref == NULL ? NULL : get_env(&attached);
  jobject target = env == NULL ? NULL : host_object(env, ref);
  if (target == NULL) {
    release_env(attached);
    return 1;
  }
  if (request->method == NULL || request->url == NULL ||
      request->body_len > (size_t)INT32_MAX ||
      (request->body_len > 0 && request->body == NULL)) {
    (*env)->DeleteLocalRef(env, target);
    release_env(attached);
    return 1;
  }

  jbyteArray method = bytes_from_cstr(env, request->method);
  jbyteArray url = bytes_from_cstr(env, request->url);
  int headers_ok = 1;
  jbyteArray headers = NULL;
  if (request->headers != NULL) {
    headers = bytes_from_cstr(env, request->headers);
    if (headers == NULL) {
      headers_ok = 0;
    }
  }
  jbyteArray body = (*env)->NewByteArray(env, (jsize)request->body_len);
  if (body != NULL && request->body_len > 0 && request->body != NULL) {
    (*env)->SetByteArrayRegion(env, body, 0, (jsize)request->body_len,
                               (const jbyte *)request->body);
  }
  if ((*env)->ExceptionCheck(env)) {
    (*env)->ExceptionClear(env);
    if (body != NULL) {
      (*env)->DeleteLocalRef(env, body);
      body = NULL;
    }
  }

  if (method != NULL && url != NULL && headers_ok && body != NULL) {
    jbyteArray answer = (jbyteArray)(*env)->CallObjectMethod(
        env, target, ref->http, method, url, headers, body,
        (jlong)request->max_response_bytes);
    if ((*env)->ExceptionCheck(env)) {
      (*env)->ExceptionClear(env);
    } else if (answer != NULL) {
      jsize size = (*env)->GetArrayLength(env, answer);
      if (size >= 8) {
        jbyte *bytes = (*env)->GetByteArrayElements(env, answer, NULL);
        if (bytes != NULL) {
          const uint8_t *wire = (const uint8_t *)bytes;
          uint32_t status = ((uint32_t)wire[0] << 24) |
                            ((uint32_t)wire[1] << 16) |
                            ((uint32_t)wire[2] << 8) | (uint32_t)wire[3];
          uint32_t header_len = ((uint32_t)wire[4] << 24) |
                                ((uint32_t)wire[5] << 16) |
                                ((uint32_t)wire[6] << 8) | (uint32_t)wire[7];
          if ((size_t)size >= (size_t)8 + (size_t)header_len) {
            char *header_text = (char *)malloc((size_t)header_len + 1);
            if (header_text != NULL) {
              if (header_len > 0) {
                memcpy(header_text, wire + 8, (size_t)header_len);
              }
              header_text[header_len] = '\0';
              if (header_len == 0 ||
                  memchr(header_text, '\0', (size_t)header_len) == NULL) {
                const uint8_t *body_pointer = wire + 8 + header_len;
                size_t body_len = (size_t)size - 8 - (size_t)header_len;
                if (save_relay_http_respond(
                        sink, (uint16_t)status,
                        header_len > 0 ? header_text : NULL,
                        body_len > 0 ? body_pointer : NULL, body_len) == 0) {
                  result = 0;
                }
              }
              wipe_and_free(header_text, (size_t)header_len);
            }
          }
          (*env)->ReleaseByteArrayElements(env, answer, bytes, JNI_ABORT);
        }
      }
      (*env)->DeleteLocalRef(env, answer);
    }
  }

  if (method != NULL) {
    (*env)->DeleteLocalRef(env, method);
  }
  if (url != NULL) {
    (*env)->DeleteLocalRef(env, url);
  }
  if (headers != NULL) {
    wipe_jbyte_array(env, headers);
    (*env)->DeleteLocalRef(env, headers);
  }
  if (body != NULL) {
    (*env)->DeleteLocalRef(env, body);
  }
  (*env)->DeleteLocalRef(env, target);
  release_env(attached);
  return result;
}

JNIEXPORT jint JNICALL JNI_OnLoad(JavaVM *vm, void *reserved) {
  (void)reserved;
  g_vm = vm;
  return JNI_VERSION_1_6;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeInit(
    JNIEnv *env, jobject thiz, jbyteArray home, jbyteArray data,
    jbyteArray config, jbyteArray documents, jobject host) {
  (void)thiz;
  Utf8Arg init_args[4] = {
      enter_utf8(env, home),
      enter_utf8(env, data),
      enter_utf8(env, config),
      enter_utf8(env, documents),
  };
  jlong arg_err = 0;
  if (!args_ok("init", init_args, 4, &arg_err)) {
    for (size_t i = 0; i < 4; i++) {
      leave_utf8(&init_args[i]);
    }
    return arg_err;
  }
  const char *home_text = init_args[0].text;
  const char *data_text = init_args[1].text;
  const char *config_text = init_args[2].text;
  const char *documents_text = init_args[3].text;

  /* Build the new host aside; the current one is replaced only if the library accepts it. */
  HostRef *fresh = (HostRef *)calloc(1, sizeof(HostRef));
  if (fresh != NULL && host != NULL) {
    jclass cls = (*env)->GetObjectClass(env, host);
    if (cls != NULL) {
      fresh->credential_get =
          (*env)->GetMethodID(env, cls, "credentialGet", "([B)[B");
      if (fresh->credential_get == NULL) {
        (*env)->ExceptionClear(env);
      }
      fresh->credential_set =
          (*env)->GetMethodID(env, cls, "credentialSet", "([B[B)Z");
      if (fresh->credential_set == NULL) {
        (*env)->ExceptionClear(env);
      }
      fresh->credential_delete =
          (*env)->GetMethodID(env, cls, "credentialDelete", "([B)Z");
      if (fresh->credential_delete == NULL) {
        (*env)->ExceptionClear(env);
      }
      fresh->http = (*env)->GetMethodID(env, cls, "http", "([B[B[B[BJ)[B");
      if (fresh->http == NULL) {
        (*env)->ExceptionClear(env);
      }
      (*env)->DeleteLocalRef(env, cls);
    }
    if (fresh->credential_get != NULL && fresh->credential_set != NULL &&
        fresh->credential_delete != NULL && fresh->http != NULL) {
      fresh->host = (*env)->NewGlobalRef(env, host);
    }
  }

  pthread_mutex_lock(&g_init_lock);
  char *line;
  if (fresh != NULL && fresh->host != NULL && home_text != NULL &&
      data_text != NULL && config_text != NULL) {
    SaveRelayHost native = {fresh, home_text, data_text, config_text,
                            documents_text, host_credential_get,
                            host_credential_set, host_credential_delete,
                            host_http};
    line = save_relay_init(&native);
  } else {
    line = save_relay_init(NULL);
  }

  /* The library took the new host only if it said so (it refuses while a download runs). */
  int accepted = fresh != NULL && fresh->host != NULL && line != NULL &&
                 strstr(line, "\"ok\":true") != NULL;
  HostRef *old = NULL;
  if (accepted) {
    pthread_rwlock_wrlock(&g_lock);
    old = g_current;
    g_current = fresh;
    if (old != NULL && old->host != NULL) {
      (*env)->DeleteGlobalRef(env, old->host);
      old->host = NULL;
    }
    pthread_rwlock_unlock(&g_lock);
  } else if (fresh != NULL) {
    if (fresh->host != NULL) {
      (*env)->DeleteGlobalRef(env, fresh->host);
    }
    wipe_bytes(fresh, sizeof(*fresh));
    free(fresh);
  }
  pthread_mutex_unlock(&g_init_lock);

  for (size_t i = 0; i < 4; i++) {
    leave_utf8(&init_args[i]);
  }
  return wrap_rust_line(line);
}

JNIEXPORT jbyteArray JNICALL Java_org_saverelay_SaveRelay_nativeRead(
    JNIEnv *env, jobject thiz, jlong pointer) {
  (void)thiz;
  const JniLine *box = (const JniLine *)(intptr_t)pointer;
  const char *line = (box == NULL || box->text == NULL) ? "" : box->text;
  size_t len = strlen(line);
  if (len > (size_t)INT32_MAX) {
    len = 0;
  }
  jbyteArray out = (*env)->NewByteArray(env, (jsize)len);
  if (out != NULL && len > 0) {
    (*env)->SetByteArrayRegion(env, out, 0, (jsize)len, (const jbyte *)line);
  }
  return out;
}

JNIEXPORT void JNICALL Java_org_saverelay_SaveRelay_nativeFree(
    JNIEnv *env, jobject thiz, jlong pointer) {
  (void)env;
  (void)thiz;
  JniLine *box = (JniLine *)(intptr_t)pointer;
  if (box == NULL) {
    return;
  }
  if (box->text != NULL) {
    size_t len = strlen(box->text);
    wipe_bytes(box->text, len);
    if (box->from_rust) {
      save_relay_free(box->text);
    } else {
      free(box->text);
    }
  }
  wipe_bytes(box, sizeof(*box));
  free(box);
}

JNIEXPORT void JNICALL Java_org_saverelay_SaveRelay_nativeShutdown(
    JNIEnv *env, jobject thiz) {
  (void)thiz;
  /* Later callbacks fail cleanly; ones already calling Java keep their own local reference.
   * The library's own copy of
   * `user_data` stays valid memory (HostRef structs are never freed). */
  pthread_mutex_lock(&g_init_lock);
  pthread_rwlock_wrlock(&g_lock);
  if (g_current != NULL && g_current->host != NULL) {
    (*env)->DeleteGlobalRef(env, g_current->host);
    g_current->host = NULL;
  }
  pthread_rwlock_unlock(&g_lock);
  pthread_mutex_unlock(&g_init_lock);
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativePull(
    JNIEnv *env, jobject thiz, jbyteArray manifest, jbyteArray saves,
    jbyteArray resolve) {
  (void)thiz;
  Utf8Arg args[3] = {
      enter_utf8(env, manifest),
      enter_utf8(env, saves),
      enter_utf8(env, resolve),
  };
  jlong result = 0;
  if (args_ok("pull", args, 3, &result)) {
    result = wrap_rust_line(
        save_relay_pull(args[0].text, args[1].text, args[2].text));
  }
  for (size_t i = 0; i < 3; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativePush(
    JNIEnv *env, jobject thiz, jbyteArray manifest, jbyteArray saves,
    jbyteArray resolve) {
  (void)thiz;
  Utf8Arg args[3] = {
      enter_utf8(env, manifest),
      enter_utf8(env, saves),
      enter_utf8(env, resolve),
  };
  jlong result = 0;
  if (args_ok("push", args, 3, &result)) {
    result = wrap_rust_line(
        save_relay_push(args[0].text, args[1].text, args[2].text));
  }
  for (size_t i = 0; i < 3; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeCheckpoint(
    JNIEnv *env, jobject thiz, jbyteArray manifest, jbyteArray saves,
    jbyteArray resolve) {
  (void)thiz;
  Utf8Arg args[3] = {
      enter_utf8(env, manifest),
      enter_utf8(env, saves),
      enter_utf8(env, resolve),
  };
  jlong result = 0;
  if (args_ok("push", args, 3, &result)) {
    result = wrap_rust_line(
        save_relay_checkpoint(args[0].text, args[1].text, args[2].text));
  }
  for (size_t i = 0; i < 3; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeRemark(
    JNIEnv *env, jobject thiz, jbyteArray game) {
  (void)thiz;
  Utf8Arg args[1] = {enter_utf8(env, game)};
  jlong result = 0;
  if (args_ok("remark", args, 1, &result)) {
    result = wrap_rust_line(save_relay_remark(args[0].text));
  }
  leave_utf8(&args[0]);
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativePushBounded(
    JNIEnv *env, jobject thiz, jbyteArray manifest, jbyteArray saves,
    jbyteArray resolve, jint timeout_ms) {
  (void)thiz;
  Utf8Arg args[3] = {
      enter_utf8(env, manifest),
      enter_utf8(env, saves),
      enter_utf8(env, resolve),
  };
  jlong result = 0;
  if (args_ok("push", args, 3, &result)) {
    result = wrap_rust_line(save_relay_push_bounded(
        args[0].text, args[1].text, args[2].text,
        timeout_ms < 0 ? 0u : (uint32_t)timeout_ms));
  }
  for (size_t i = 0; i < 3; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeStatus(
    JNIEnv *env, jobject thiz, jbyteArray manifest, jbyteArray saves) {
  (void)thiz;
  Utf8Arg args[2] = {
      enter_utf8(env, manifest),
      enter_utf8(env, saves),
  };
  jlong result = 0;
  if (args_ok("status", args, 2, &result)) {
    result = wrap_rust_line(save_relay_status(args[0].text, args[1].text));
  }
  for (size_t i = 0; i < 2; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativePullAnyway(
    JNIEnv *env, jobject thiz, jbyteArray manifest, jbyteArray saves,
    jbyteArray resolve) {
  (void)thiz;
  Utf8Arg args[3] = {
      enter_utf8(env, manifest),
      enter_utf8(env, saves),
      enter_utf8(env, resolve),
  };
  jlong result = 0;
  if (args_ok("pull", args, 3, &result)) {
    result = wrap_rust_line(
        save_relay_pull_anyway(args[0].text, args[1].text, args[2].text));
  }
  for (size_t i = 0; i < 3; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeResolveConflict(
    JNIEnv *env, jobject thiz, jbyteArray report_json) {
  (void)thiz;
  Utf8Arg args[1] = {enter_utf8(env, report_json)};
  jlong result = 0;
  if (args_ok("resolve-conflict", args, 1, &result)) {
    result = wrap_rust_line(save_relay_resolve_conflict(args[0].text));
  }
  leave_utf8(&args[0]);
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeHistory(
    JNIEnv *env, jobject thiz, jbyteArray game) {
  (void)thiz;
  Utf8Arg args[1] = {enter_utf8(env, game)};
  jlong result = 0;
  if (args_ok("history", args, 1, &result)) {
    result = wrap_rust_line(save_relay_history(args[0].text));
  }
  leave_utf8(&args[0]);
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeRestore(
    JNIEnv *env, jobject thiz, jbyteArray manifest, jbyteArray saves,
    jbyteArray entry) {
  (void)thiz;
  Utf8Arg args[3] = {
      enter_utf8(env, manifest),
      enter_utf8(env, saves),
      enter_utf8(env, entry),
  };
  jlong result = 0;
  if (args_ok("restore", args, 3, &result)) {
    result = wrap_rust_line(
        save_relay_restore(args[0].text, args[1].text, args[2].text));
  }
  for (size_t i = 0; i < 3; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeWhereOpen(
    JNIEnv *env, jobject thiz) {
  (void)env;
  (void)thiz;
  return wrap_rust_line(save_relay_where_open());
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeSignOut(
    JNIEnv *env, jobject thiz) {
  (void)env;
  (void)thiz;
  return wrap_rust_line(save_relay_sign_out());
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeSyncOff(
    JNIEnv *env, jobject thiz) {
  (void)env;
  (void)thiz;
  return wrap_rust_line(save_relay_sync_off());
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeAccountStatus(
    JNIEnv *env, jobject thiz) {
  (void)env;
  (void)thiz;
  return wrap_rust_line(save_relay_account_status());
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeMirrorStatus(
    JNIEnv *env, jobject thiz) {
  (void)env;
  (void)thiz;
  return wrap_rust_line(save_relay_mirror_status());
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeMirrorSync(
    JNIEnv *env, jobject thiz) {
  (void)env;
  (void)thiz;
  return wrap_rust_line(save_relay_mirror_sync());
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeMirrorOff(
    JNIEnv *env, jobject thiz) {
  (void)env;
  (void)thiz;
  return wrap_rust_line(save_relay_mirror_off());
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeSetup(
    JNIEnv *env, jobject thiz, jbyteArray server, jbyteArray user,
    jbyteArray password, jbyteArray device, jbyteArray root) {
  (void)thiz;
  Utf8Arg args[5] = {
      enter_utf8(env, server),   enter_utf8(env, user),
      enter_utf8(env, password), enter_utf8(env, device),
      enter_utf8(env, root),
  };
  jlong result = 0;
  if (args_ok("setup", args, 5, &result)) {
    result = wrap_rust_line(save_relay_setup(
        args[0].text, args[1].text, args[2].text, args[3].text, args[4].text));
  }
  for (size_t i = 0; i < 5; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeSignInStart(
    JNIEnv *env, jobject thiz, jbyteArray service, jbyteArray redirect,
    jbyteArray device, jbyteArray root) {
  (void)thiz;
  Utf8Arg args[4] = {
      enter_utf8(env, service),
      enter_utf8(env, redirect),
      enter_utf8(env, device),
      enter_utf8(env, root),
  };
  jlong result = 0;
  if (args_ok("setup", args, 4, &result)) {
    result = wrap_rust_line(save_relay_sign_in_start(
        args[0].text, args[1].text, args[2].text, args[3].text));
  }
  for (size_t i = 0; i < 4; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeSignInFinish(
    JNIEnv *env, jobject thiz, jbyteArray redirect) {
  (void)thiz;
  Utf8Arg args[1] = {enter_utf8(env, redirect)};
  jlong result = 0;
  if (args_ok("setup", args, 1, &result)) {
    result = wrap_rust_line(save_relay_sign_in_finish(args[0].text));
  }
  leave_utf8(&args[0]);
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeMirrorSignInStart(
    JNIEnv *env, jobject thiz, jbyteArray service, jbyteArray redirect,
    jbyteArray device, jbyteArray root) {
  (void)thiz;
  Utf8Arg args[4] = {
      enter_utf8(env, service),
      enter_utf8(env, redirect),
      enter_utf8(env, device),
      enter_utf8(env, root),
  };
  jlong result = 0;
  if (args_ok("setup", args, 4, &result)) {
    result = wrap_rust_line(save_relay_mirror_sign_in_start(
        args[0].text, args[1].text, args[2].text, args[3].text));
  }
  for (size_t i = 0; i < 4; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeMirrorSignInFinish(
    JNIEnv *env, jobject thiz, jbyteArray redirect) {
  (void)thiz;
  Utf8Arg args[1] = {enter_utf8(env, redirect)};
  jlong result = 0;
  if (args_ok("setup", args, 1, &result)) {
    result = wrap_rust_line(save_relay_mirror_sign_in_finish(args[0].text));
  }
  leave_utf8(&args[0]);
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeGameFilesPlan(
    JNIEnv *env, jobject thiz, jbyteArray app, jbyteArray dest,
    jbyteArray state) {
  (void)thiz;
  Utf8Arg args[3] = {
      enter_utf8(env, app),
      enter_utf8(env, dest),
      enter_utf8(env, state),
  };
  jlong result = 0;
  if (args_ok("game-files-plan", args, 3, &result)) {
    result = wrap_rust_line(
        save_relay_game_files_plan(args[0].text, args[1].text, args[2].text));
  }
  for (size_t i = 0; i < 3; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeGameFilesDownload(
    JNIEnv *env, jobject thiz, jbyteArray app, jbyteArray dest,
    jbyteArray state) {
  (void)thiz;
  Utf8Arg args[3] = {
      enter_utf8(env, app),
      enter_utf8(env, dest),
      enter_utf8(env, state),
  };
  jlong result = 0;
  if (args_ok("game-files-download", args, 3, &result)) {
    result = wrap_rust_line(save_relay_game_files_download(
        args[0].text, args[1].text, args[2].text));
  }
  for (size_t i = 0; i < 3; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeGameFilesInstalled(
    JNIEnv *env, jobject thiz, jbyteArray app, jbyteArray dest,
    jbyteArray state) {
  (void)thiz;
  Utf8Arg args[3] = {
      enter_utf8(env, app),
      enter_utf8(env, dest),
      enter_utf8(env, state),
  };
  jlong result = 0;
  if (args_ok("game-files-installed", args, 3, &result)) {
    result = wrap_rust_line(save_relay_game_files_installed(
        args[0].text, args[1].text, args[2].text));
  }
  for (size_t i = 0; i < 3; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL
Java_org_saverelay_SaveRelay_nativeGameFilesPublishExternal(
    JNIEnv *env, jobject thiz, jbyteArray app, jbyteArray dest,
    jbyteArray state, jbyteArray manifest, jbyteArray path,
    jbyteArray downloaded) {
  (void)thiz;
  Utf8Arg args[6] = {
      enter_utf8(env, app),      enter_utf8(env, dest),
      enter_utf8(env, state),    enter_utf8(env, manifest),
      enter_utf8(env, path),     enter_utf8(env, downloaded),
  };
  jlong result = 0;
  if (args_ok("game-files-publish-external", args, 6, &result)) {
    result = wrap_rust_line(save_relay_game_files_publish_external(
        args[0].text, args[1].text, args[2].text, args[3].text, args[4].text,
        args[5].text));
  }
  for (size_t i = 0; i < 6; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL
Java_org_saverelay_SaveRelay_nativeGameFilesInstalledWithVerify(
    JNIEnv *env, jobject thiz, jbyteArray app, jbyteArray dest,
    jbyteArray state, jboolean verify) {
  (void)thiz;
  Utf8Arg args[3] = {
      enter_utf8(env, app),
      enter_utf8(env, dest),
      enter_utf8(env, state),
  };
  jlong result = 0;
  if (args_ok("game-files-installed", args, 3, &result)) {
    result = wrap_rust_line(save_relay_game_files_installed_with_verify(
        args[0].text, args[1].text, args[2].text, verify ? 1 : 0));
  }
  for (size_t i = 0; i < 3; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeGameFilesPlanLegacy(
    JNIEnv *env, jobject thiz, jbyteArray app, jbyteArray dest,
    jbyteArray state, jbyteArray root) {
  (void)thiz;
  Utf8Arg args[4] = {
      enter_utf8(env, app),
      enter_utf8(env, dest),
      enter_utf8(env, state),
      enter_utf8(env, root),
  };
  jlong result = 0;
  if (args_ok("game-files-plan", args, 4, &result)) {
    result = wrap_rust_line(save_relay_game_files_plan_legacy(
        args[0].text, args[1].text, args[2].text, args[3].text));
  }
  for (size_t i = 0; i < 4; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL
Java_org_saverelay_SaveRelay_nativeGameFilesDownloadLegacy(
    JNIEnv *env, jobject thiz, jbyteArray app, jbyteArray dest,
    jbyteArray state, jbyteArray root) {
  (void)thiz;
  Utf8Arg args[4] = {
      enter_utf8(env, app),
      enter_utf8(env, dest),
      enter_utf8(env, state),
      enter_utf8(env, root),
  };
  jlong result = 0;
  if (args_ok("game-files-download", args, 4, &result)) {
    result = wrap_rust_line(save_relay_game_files_download_legacy(
        args[0].text, args[1].text, args[2].text, args[3].text));
  }
  for (size_t i = 0; i < 4; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

/* #501: the same game-files functions with `expect_build_ids` (a JSON array of the build ids
 * this host accepts; compared without regard to case, any one matching passes) and
 * `expect_abi` (the runtime ABI, compared exactly) as trailing arguments. Null means none. */
JNIEXPORT jlong JNICALL
Java_org_saverelay_SaveRelay_nativeGameFilesPlanExpecting(
    JNIEnv *env, jobject thiz, jbyteArray app, jbyteArray dest,
    jbyteArray state, jbyteArray expect_build_ids, jbyteArray expect_abi) {
  (void)thiz;
  Utf8Arg args[5] = {
      enter_utf8(env, app),
      enter_utf8(env, dest),
      enter_utf8(env, state),
      enter_utf8(env, expect_build_ids),
      enter_utf8(env, expect_abi),
  };
  jlong result = 0;
  if (args_ok("game-files-plan", args, 5, &result)) {
    result = wrap_rust_line(save_relay_game_files_plan_expecting(
        args[0].text, args[1].text, args[2].text, args[3].text, args[4].text));
  }
  for (size_t i = 0; i < 5; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL
Java_org_saverelay_SaveRelay_nativeGameFilesPlanLegacyExpecting(
    JNIEnv *env, jobject thiz, jbyteArray app, jbyteArray dest,
    jbyteArray state, jbyteArray root, jbyteArray expect_build_ids,
    jbyteArray expect_abi) {
  (void)thiz;
  Utf8Arg args[6] = {
      enter_utf8(env, app),
      enter_utf8(env, dest),
      enter_utf8(env, state),
      enter_utf8(env, root),
      enter_utf8(env, expect_build_ids),
      enter_utf8(env, expect_abi),
  };
  jlong result = 0;
  if (args_ok("game-files-plan", args, 6, &result)) {
    result = wrap_rust_line(save_relay_game_files_plan_legacy_expecting(
        args[0].text, args[1].text, args[2].text, args[3].text, args[4].text,
        args[5].text));
  }
  for (size_t i = 0; i < 6; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL
Java_org_saverelay_SaveRelay_nativeGameFilesDownloadExpecting(
    JNIEnv *env, jobject thiz, jbyteArray app, jbyteArray dest,
    jbyteArray state, jbyteArray expect_build_ids, jbyteArray expect_abi) {
  (void)thiz;
  Utf8Arg args[5] = {
      enter_utf8(env, app),
      enter_utf8(env, dest),
      enter_utf8(env, state),
      enter_utf8(env, expect_build_ids),
      enter_utf8(env, expect_abi),
  };
  jlong result = 0;
  if (args_ok("game-files-download", args, 5, &result)) {
    result = wrap_rust_line(save_relay_game_files_download_expecting(
        args[0].text, args[1].text, args[2].text, args[3].text, args[4].text));
  }
  for (size_t i = 0; i < 5; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL
Java_org_saverelay_SaveRelay_nativeGameFilesDownloadLegacyExpecting(
    JNIEnv *env, jobject thiz, jbyteArray app, jbyteArray dest,
    jbyteArray state, jbyteArray root, jbyteArray expect_build_ids,
    jbyteArray expect_abi) {
  (void)thiz;
  Utf8Arg args[6] = {
      enter_utf8(env, app),
      enter_utf8(env, dest),
      enter_utf8(env, state),
      enter_utf8(env, root),
      enter_utf8(env, expect_build_ids),
      enter_utf8(env, expect_abi),
  };
  jlong result = 0;
  if (args_ok("game-files-download", args, 6, &result)) {
    result = wrap_rust_line(save_relay_game_files_download_legacy_expecting(
        args[0].text, args[1].text, args[2].text, args[3].text, args[4].text,
        args[5].text));
  }
  for (size_t i = 0; i < 6; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL
Java_org_saverelay_SaveRelay_nativeGameFilesDownloadReadOnly(
    JNIEnv *env, jobject thiz, jbyteArray app, jbyteArray dest,
    jbyteArray state, jbyteArray root, jbyteArray expect_build_ids,
    jbyteArray expect_abi) {
  (void)thiz;
  Utf8Arg args[6] = {
      enter_utf8(env, app),
      enter_utf8(env, dest),
      enter_utf8(env, state),
      enter_utf8(env, root),
      enter_utf8(env, expect_build_ids),
      enter_utf8(env, expect_abi),
  };
  jlong result = 0;
  if (args_ok("game-files-download", args, 6, &result)) {
    result = wrap_rust_line(save_relay_game_files_download_read_only(
        args[0].text, args[1].text, args[2].text, args[3].text, args[4].text,
        args[5].text));
  }
  for (size_t i = 0; i < 6; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeGameFilesProgress(
    JNIEnv *env, jobject thiz) {
  (void)env;
  (void)thiz;
  return wrap_rust_line(save_relay_game_files_progress());
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeGameFilesCancel(
    JNIEnv *env, jobject thiz) {
  (void)env;
  (void)thiz;
  return wrap_rust_line(save_relay_game_files_cancel());
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeGameFilesCleanup(
    JNIEnv *env, jobject thiz, jbyteArray state) {
  (void)thiz;
  Utf8Arg args[1] = {enter_utf8(env, state)};
  jlong result = 0;
  if (args_ok("game-files-cleanup", args, 1, &result)) {
    result = wrap_rust_line(save_relay_game_files_cleanup(args[0].text));
  }
  leave_utf8(&args[0]);
  return result;
}

JNIEXPORT jint JNICALL Java_org_saverelay_SaveRelay_nativeInterfaceVersion(
    JNIEnv *env, jclass clazz) {
  (void)env;
  (void)clazz;
  return (jint)save_relay_interface_version();
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeGameFilesList(
    JNIEnv *env, jobject thiz) {
  (void)env;
  (void)thiz;
  return wrap_rust_line(save_relay_game_files_list());
}

JNIEXPORT jint JNICALL Java_org_saverelay_SaveRelay_nativeGameFilesVersion(
    JNIEnv *env, jobject thiz) {
  (void)env;
  (void)thiz;
  return (jint)save_relay_game_files_version();
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeDownloadGameFiles(
    JNIEnv *env, jobject thiz, jbyteArray manifest, jbyteArray dest) {
  (void)thiz;
  Utf8Arg args[2] = {
      enter_utf8(env, manifest),
      enter_utf8(env, dest),
  };
  jlong result = 0;
  if (args_ok("game-files", args, 2, &result)) {
    result = wrap_rust_line(
        save_relay_download_game_files(args[0].text, args[1].text));
  }
  for (size_t i = 0; i < 2; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeGameFilesStatus(
    JNIEnv *env, jobject thiz, jbyteArray manifest, jbyteArray dest) {
  (void)thiz;
  Utf8Arg args[2] = {
      enter_utf8(env, manifest),
      enter_utf8(env, dest),
  };
  jlong result = 0;
  if (args_ok("game-files-status", args, 2, &result)) {
    result = wrap_rust_line(
        save_relay_game_files_status(args[0].text, args[1].text));
  }
  for (size_t i = 0; i < 2; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

/*
 * Phone home-network hub (#535): JNI shims for `org.saverelay.SaveRelay` over `save_relay_hub_*`
 * (#532, #534). Adapted from iannitram/ACNH-Universal at d088071a0c69674ad3d38ca55c1cb2a9a44c6b2e
 * (MIT; see NOTICE): runtime/src/hub_android.cpp (lines 1-68). Strings cross JNI exclusively as
 * standard UTF-8 `jbyteArray` values (#779).
 */

/*
 * JNI entry point for `SaveRelay.hubVersion`: returns `save_relay_hub_version()` (`1` when built
 * with `hub`, `0` without it).
 */
JNIEXPORT jint JNICALL Java_org_saverelay_SaveRelay_nativeHubVersion(
    JNIEnv *env, jobject thiz) {
  (void)env;
  (void)thiz;
  return (jint)save_relay_hub_version();
}

/*
 * JNI entry point for `SaveRelay.hubDiscover`: validates UTF-8 `app` and non-negative
 * `timeout_ms`, runs `save_relay_hub_discover`, and boxes its `"hub-find"` JSON envelope.
 */
JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeHubDiscover(
    JNIEnv *env, jobject thiz, jbyteArray app, jint timeout_ms) {
  (void)thiz;
  Utf8Arg args[1] = {enter_utf8(env, app)};
  jlong result = 0;
  if (args_ok("hub-find", args, 1, &result)) {
    if (timeout_ms < 0) {
      result = wrap_c_error("hub-find", "timeout_ms must not be negative");
    } else {
      result = wrap_rust_line(
          save_relay_hub_discover(args[0].text, (uint32_t)timeout_ms));
    }
  }
  leave_utf8(&args[0]);
  return result;
}

/*
 * JNI entry point for `SaveRelay.hubPaired`: reads the remembered paired hub and paired peer names
 * for `app` without network mDNS and boxes its `"hub-paired"` JSON envelope.
 */
JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeHubPaired(
    JNIEnv *env, jobject thiz, jbyteArray app) {
  (void)thiz;
  Utf8Arg args[1] = {enter_utf8(env, app)};
  jlong result = 0;
  if (args_ok("hub-paired", args, 1, &result)) {
    result = wrap_rust_line(save_relay_hub_paired(args[0].text));
  }
  leave_utf8(&args[0]);
  return result;
}

/*
 * JNI entry point for `SaveRelay.hubPairStart`: validates UTF-8 `app`, `address`, and `hub_name`,
 * opens the six-digit pairing exchange, and boxes its `"hub-pair"` prompt JSON envelope.
 */
JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeHubPairStart(
    JNIEnv *env, jobject thiz, jbyteArray app, jbyteArray address,
    jbyteArray hub_name) {
  (void)thiz;
  Utf8Arg args[3] = {
      enter_utf8(env, app),
      enter_utf8(env, address),
      enter_utf8(env, hub_name),
  };
  jlong result = 0;
  if (args_ok("hub-pair", args, 3, &result)) {
    result = wrap_rust_line(
        save_relay_hub_pair_start(args[0].text, args[1].text, args[2].text));
  }
  for (size_t i = 0; i < 3; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

/*
 * JNI entry point for `SaveRelay.hubPairFinish`: finishes the held pairing exchange (`accept != 0`
 * confirms; `accept == 0` declines as Back) and boxes its `"hub-pair"` JSON envelope.
 */
JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeHubPairFinish(
    JNIEnv *env, jobject thiz, jint accept) {
  (void)env;
  (void)thiz;
  return wrap_rust_line(save_relay_hub_pair_finish((int)accept));
}

/*
 * JNI entry point for `SaveRelay.hubPull`: pulls published game files for `app` from a paired
 * home-network hub (`address` may be NULL or empty) into `dest` staged under `state`, sharing the
 * game-files download slot, and boxes its `"hub-pull"` JSON envelope.
 */
JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeHubPull(
    JNIEnv *env, jobject thiz, jbyteArray app, jbyteArray address,
    jbyteArray dest, jbyteArray state) {
  (void)thiz;
  Utf8Arg args[4] = {
      enter_utf8(env, app),
      enter_utf8(env, address),
      enter_utf8(env, dest),
      enter_utf8(env, state),
  };
  jlong result = 0;
  if (args_ok("hub-pull", args, 4, &result)) {
    result = wrap_rust_line(save_relay_hub_pull(args[0].text, args[1].text,
                                                args[2].text, args[3].text));
  }
  for (size_t i = 0; i < 4; i++) {
    leave_utf8(&args[i]);
  }
  return result;
}

/*
 * Phone save-sync session controller (#519): JNI shims for `org.saverelay.SaveRelaySession` over
 * `save_relay_session_*` (#514), including the JSON prompt callback bridge (`session_ask`).
 * Adapted from iannitram/ACNH-Universal at d088071a (MIT): runtime/src/relay_android.cpp.
 * Strings cross JNI exclusively as standard UTF-8 `jbyteArray` values (#779).
 */
typedef struct SessionAskContext {
  jobject bridge;
  jmethodID ask;
} SessionAskContext;

/*
 * C prompt callback passed to the Rust session controller: forwards `request_json` to
 * `JniSessionAskBridge.ask([B)[B` as standard UTF-8 bytes, wipes transient JNI arrays, and
 * returns a `malloc`-allocated UTF-8 reply string (or NULL on exception/teardown).
 */
static char *session_ask(void *user_data, const char *request_json) {
  SessionAskContext *ctx = (SessionAskContext *)user_data;
  if (ctx == NULL || ctx->bridge == NULL || ctx->ask == NULL ||
      request_json == NULL) {
    return NULL;
  }
  int attached = 0;
  JNIEnv *env = get_env(&attached);
  if (env == NULL) {
    return NULL;
  }
  char *reply_text = NULL;
  jbyteArray jrequest = bytes_from_cstr(env, request_json);
  if (jrequest != NULL) {
    jbyteArray jreply = (jbyteArray)(*env)->CallObjectMethod(
        env, ctx->bridge, ctx->ask, jrequest);
    if ((*env)->ExceptionCheck(env)) {
      /* Callbacks must always return normally to Rust; null selects the harmless default. */
      (*env)->ExceptionClear(env);
    } else if (jreply != NULL) {
      size_t reply_len = 0;
      if (utf8_cstr_from_bytes(env, jreply, &reply_text, &reply_len) != 1) {
        reply_text = NULL;
      }
      wipe_jbyte_array(env, jreply);
      (*env)->DeleteLocalRef(env, jreply);
    }
    wipe_jbyte_array(env, jrequest);
    (*env)->DeleteLocalRef(env, jrequest);
  }
  release_env(attached);
  return reply_text;
}

/*
 * Copy a boxed Rust JSON envelope handle into a freshly allocated UTF-8 `jbyteArray` and
 * immediately wipe and free the native envelope box.
 */
static jbyteArray finish_line_bytes(JNIEnv *env, jlong pointer) {
  jbyteArray out = Java_org_saverelay_SaveRelay_nativeRead(env, NULL, pointer);
  Java_org_saverelay_SaveRelay_nativeFree(env, NULL, pointer);
  return out;
}

/*
 * JNI entry point for `SaveRelaySession.beforeGame`: validates UTF-8 `manifest` and `saves` byte
 * arrays, pins `ask_bridge` in a global ref when non-null, runs the before-game controller, and
 * returns its UTF-8 JSON envelope bytes.
 */
JNIEXPORT jbyteArray JNICALL
Java_org_saverelay_SaveRelaySession_nativeSessionBeforeGame(
    JNIEnv *env, jobject thiz, jbyteArray manifest, jbyteArray saves,
    jobject ask_bridge) {
  (void)thiz;
  Utf8Arg args[2] = {
      enter_utf8(env, manifest),
      enter_utf8(env, saves),
  };
  jlong line = 0;
  if (args_ok("session-before-game", args, 2, &line)) {
    if (ask_bridge == NULL) {
      line = wrap_rust_line(
          save_relay_session_before_game(args[0].text, args[1].text, NULL, NULL));
    } else {
      SessionAskContext ctx = {NULL, NULL};
      jclass cls = (*env)->GetObjectClass(env, ask_bridge);
      if (cls != NULL) {
        ctx.ask = (*env)->GetMethodID(env, cls, "ask", "([B)[B");
        if (ctx.ask == NULL) {
          (*env)->ExceptionClear(env);
        }
        (*env)->DeleteLocalRef(env, cls);
      }
      if (ctx.ask != NULL) {
        ctx.bridge = (*env)->NewGlobalRef(env, ask_bridge);
        if ((*env)->ExceptionCheck(env)) {
          (*env)->ExceptionClear(env);
          ctx.bridge = NULL;
        }
      }
      if (ctx.bridge != NULL && ctx.ask != NULL) {
        line = wrap_rust_line(save_relay_session_before_game(
            args[0].text, args[1].text, session_ask, &ctx));
        (*env)->DeleteGlobalRef(env, ctx.bridge);
        wipe_bytes(&ctx, sizeof(ctx));
      } else {
        line = wrap_c_error("session-before-game",
                            "ask bridge lacks ask([B)[B method");
      }
    }
  }
  for (size_t i = 0; i < 2; i++) {
    leave_utf8(&args[i]);
  }
  return finish_line_bytes(env, line);
}

/*
 * JNI entry point for `SaveRelaySession.afterGame`: validates UTF-8 `manifest` and `saves` plus
 * non-negative `timeout_ms`, runs the bounded final push, and returns its UTF-8 JSON envelope.
 */
JNIEXPORT jbyteArray JNICALL
Java_org_saverelay_SaveRelaySession_nativeSessionAfterGame(
    JNIEnv *env, jobject thiz, jbyteArray manifest, jbyteArray saves,
    jint timeout_ms) {
  (void)thiz;
  Utf8Arg args[2] = {
      enter_utf8(env, manifest),
      enter_utf8(env, saves),
  };
  jlong line = 0;
  if (args_ok("session-after-game", args, 2, &line)) {
    if (timeout_ms < 0) {
      line = wrap_c_error("session-after-game",
                          "timeout_ms must not be negative");
    } else {
      line = wrap_rust_line(save_relay_session_after_game(
          args[0].text, args[1].text, (uint32_t)timeout_ms));
    }
  }
  for (size_t i = 0; i < 2; i++) {
    leave_utf8(&args[i]);
  }
  return finish_line_bytes(env, line);
}

/*
 * JNI entry point for `SaveRelaySession.background`: runs a silent pause-time checkpoint push
 * keeping this device's open-elsewhere mark and returns its UTF-8 JSON envelope.
 */
JNIEXPORT jbyteArray JNICALL
Java_org_saverelay_SaveRelaySession_nativeSessionBackground(
    JNIEnv *env, jobject thiz, jbyteArray manifest, jbyteArray saves) {
  (void)thiz;
  Utf8Arg args[2] = {
      enter_utf8(env, manifest),
      enter_utf8(env, saves),
  };
  jlong line = 0;
  if (args_ok("session-background", args, 2, &line)) {
    line = wrap_rust_line(
        save_relay_session_background(args[0].text, args[1].text));
  }
  for (size_t i = 0; i < 2; i++) {
    leave_utf8(&args[i]);
  }
  return finish_line_bytes(env, line);
}

/*
 * JNI entry point for `SaveRelaySession.resume`: re-asserts this device's open-elsewhere mark and
 * retries pending mirror catch-up on foreground resume, returning its UTF-8 JSON envelope.
 */
JNIEXPORT jbyteArray JNICALL
Java_org_saverelay_SaveRelaySession_nativeSessionResume(
    JNIEnv *env, jobject thiz, jbyteArray manifest, jbyteArray saves) {
  (void)thiz;
  Utf8Arg args[2] = {
      enter_utf8(env, manifest),
      enter_utf8(env, saves),
  };
  jlong line = 0;
  if (args_ok("session-resume", args, 2, &line)) {
    line = wrap_rust_line(
        save_relay_session_resume(args[0].text, args[1].text));
  }
  for (size_t i = 0; i < 2; i++) {
    leave_utf8(&args[i]);
  }
  return finish_line_bytes(env, line);
}

/*
 * JNI entry point for `SaveRelaySession.syncNow`: runs an in-game manual sync check/push and
 * returns its UTF-8 JSON envelope.
 */
JNIEXPORT jbyteArray JNICALL
Java_org_saverelay_SaveRelaySession_nativeSessionSyncNow(
    JNIEnv *env, jobject thiz, jbyteArray manifest, jbyteArray saves) {
  (void)thiz;
  Utf8Arg args[2] = {
      enter_utf8(env, manifest),
      enter_utf8(env, saves),
  };
  jlong line = 0;
  if (args_ok("session-sync-now", args, 2, &line)) {
    line = wrap_rust_line(
        save_relay_session_sync_now(args[0].text, args[1].text));
  }
  for (size_t i = 0; i < 2; i++) {
    leave_utf8(&args[i]);
  }
  return finish_line_bytes(env, line);
}

/*
 * JNI entry point for `SaveRelaySession.status`: reads non-blocking local session readiness,
 * `push_waiting`, and last `Sync now` outcome, returning its UTF-8 JSON envelope.
 */
JNIEXPORT jbyteArray JNICALL
Java_org_saverelay_SaveRelaySession_nativeSessionStatus(
    JNIEnv *env, jobject thiz, jbyteArray manifest, jbyteArray saves) {
  (void)thiz;
  Utf8Arg args[2] = {
      enter_utf8(env, manifest),
      enter_utf8(env, saves),
  };
  jlong line = 0;
  if (args_ok("session-status", args, 2, &line)) {
    line = wrap_rust_line(
        save_relay_session_status(args[0].text, args[1].text));
  }
  for (size_t i = 0; i < 2; i++) {
    leave_utf8(&args[i]);
  }
  return finish_line_bytes(env, line);
}
