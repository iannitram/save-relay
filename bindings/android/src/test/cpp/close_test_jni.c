// SPDX-License-Identifier: MIT
// A stand-in for the native library in SaveRelayCloseTest (#904): only the natives that
// creating a SaveRelay, one game-files download and close() reach. Each of download, cancel and
// shutdown calls into the test's CloseProbe, which counts it or holds it.
#include <jni.h>

static void probe(JNIEnv *env, const char *method) {
    jclass cls = (*env)->FindClass(env, "org/saverelay/CloseProbe");
    if (cls == NULL) return;
    jmethodID id = (*env)->GetStaticMethodID(env, cls, method, "()V");
    if (id != NULL) (*env)->CallStaticVoidMethod(env, cls, id);
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeInit(
    JNIEnv *env, jobject self, jbyteArray home, jbyteArray data, jbyteArray config,
    jbyteArray documents, jobject host) {
    return 1; // any non-zero answer: nativeRead below gives its text
}

JNIEXPORT jbyteArray JNICALL Java_org_saverelay_SaveRelay_nativeRead(
    JNIEnv *env, jobject self, jlong pointer) {
    static const char ok[] = "{\"ok\":true}";
    jbyteArray bytes = (*env)->NewByteArray(env, sizeof ok - 1);
    if (bytes != NULL) {
        (*env)->SetByteArrayRegion(env, bytes, 0, sizeof ok - 1, (const jbyte *)ok);
    }
    return bytes;
}

JNIEXPORT void JNICALL Java_org_saverelay_SaveRelay_nativeFree(
    JNIEnv *env, jobject self, jlong pointer) {}

JNIEXPORT void JNICALL Java_org_saverelay_SaveRelay_nativeShutdown(JNIEnv *env, jobject self) {
    probe(env, "onShutdown");
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeGameFilesDownload(
    JNIEnv *env, jobject self, jbyteArray app, jbyteArray dest, jbyteArray state) {
    probe(env, "onDownload");
    return 0;
}

JNIEXPORT jlong JNICALL Java_org_saverelay_SaveRelay_nativeGameFilesCancel(
    JNIEnv *env, jobject self) {
    probe(env, "onCancel");
    return 0;
}
