// @vitest-environment jsdom
// #440: a sign-in the panel starts can be finished there, with a controller only. Google's
// device flow finishes by itself; Dropbox's code is typed into the panel and sent to
// `setup --finish` (its standard input, never the command line).
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import setupDropbox from "./fixtures/setup-dropbox.json";
import type { Envelope, SetupData, SignInPrompt } from "./api.ts";
import { App } from "./App.tsx";
import type { ApiArgs, ApiCommand, Bridge } from "./bridge.ts";
import { fixtureBridge } from "./fixtureBridge.ts";
import { SignInView } from "./views.tsx";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

let host: HTMLElement;
let root: Root;

beforeEach(() => {
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});
afterEach(() => {
  act(() => root.unmount());
  host.remove();
});

const focused = () => (document.activeElement as HTMLElement | null)?.dataset?.focus ?? null;
const control = (id: string) => host.querySelector<HTMLElement>(`[data-focus="${id}"]`);
const noop = () => undefined;
const dropbox = setupDropbox.data as SignInPrompt;
const done: SetupData = {
  service: "dropbox", server: "dropbox", user: "player@example.com",
  device: "amd-handheld", root: "SaveRelay", credential_store: "secret-service",
};

function press(target: EventTarget, key: string) {
  act(() => {
    target.dispatchEvent(new KeyboardEvent("keydown", { key, bubbles: true, cancelable: true }));
  });
}

/** Type into a React-controlled input the way the on-screen keyboard does. */
function type(input: HTMLInputElement, text: string) {
  const set = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")!.set!;
  act(() => {
    set.call(input, text);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

/** The fixture bridge, with `setup --finish` answered by `finish` and every call recorded. */
function recording(finish: (args: ApiArgs) => Promise<Envelope<SetupData>>) {
  const inner = fixtureBridge();
  const calls: [ApiCommand, ApiArgs][] = [];
  const bridge: Bridge = {
    call<T>(command: ApiCommand, args: ApiArgs) {
      calls.push([command, args]);
      if (command === "setup" && args.finish) return finish(args) as Promise<Envelope<T>>;
      return inner.call<T>(command, args);
    },
  };
  return { bridge, calls };
}

async function openSignIn(bridge: Bridge, service: "gdrive" | "dropbox") {
  await act(async () => root.render(<App bridge={bridge} pictureUrl={() => null} token={null} />));
  await act(async () => control("signin")!.click());
  await act(async () => control(service)!.click());
}

describe("the Dropbox sign-in view", () => {
  it("asks for the code in the panel and never shows a command line", () => {
    act(() => root.render(<SignInView prompt={dropbox} error={null} onPick={noop} onBack={noop} />));
    expect(host.textContent).toContain("Code from Dropbox");
    expect(host.textContent).not.toMatch(/setup|--finish|run /);
    expect(control("signin-code")?.tagName).toBe("INPUT");
    expect((control("finish") as HTMLButtonElement).disabled).toBe(true);
  });

  it("is reachable with the D-pad: Back, the code, then Finish once a code is typed", () => {
    act(() => root.render(<SignInView prompt={dropbox} error={null} onPick={noop} onBack={noop} />));
    expect(focused()).toBe("back");
    press(document.activeElement!, "ArrowDown");
    expect(focused()).toBe("signin-code");
    type(control("signin-code") as HTMLInputElement, "abc");
    press(document.activeElement!, "ArrowDown");
    expect(focused()).toBe("finish");
  });

  it("finishes with the trimmed code, once", () => {
    const onFinish = vi.fn();
    act(() => root.render(<SignInView prompt={dropbox} error={null} onFinish={onFinish} onPick={noop} onBack={noop} />));
    type(control("signin-code") as HTMLInputElement, "  aBc-123  ");
    act(() => control("finish")!.click());
    expect(onFinish).toHaveBeenCalledExactlyOnceWith("aBc-123");
  });

  it("shows the account once signed in", () => {
    act(() => root.render(<SignInView prompt={dropbox} error={null} done={done} onPick={noop} onBack={noop} />));
    expect(host.textContent).toContain("Signed in");
    expect(host.textContent).toContain("player@example.com");
    expect(control("signin-code")).toBeNull();
  });
});

describe("Finish stays unavailable until a code is typed (#477)", () => {
  const finish = () => control("finish") as HTMLButtonElement;

  it("is disabled with an empty code", () => {
    act(() => root.render(<SignInView prompt={dropbox} error={null} onFinish={noop} onPick={noop} onBack={noop} />));
    expect(finish().disabled).toBe(true);
  });

  it("is disabled with only spaces", () => {
    act(() => root.render(<SignInView prompt={dropbox} error={null} onFinish={noop} onPick={noop} onBack={noop} />));
    type(control("signin-code") as HTMLInputElement, "   ");
    expect(finish().disabled).toBe(true);
  });

  it("is enabled once a code is typed", () => {
    act(() => root.render(<SignInView prompt={dropbox} error={null} onFinish={noop} onPick={noop} onBack={noop} />));
    type(control("signin-code") as HTMLInputElement, "abc");
    expect(finish().disabled).toBe(false);
  });

  it("calls nothing when pressed while disabled", () => {
    const onFinish = vi.fn();
    act(() => root.render(<SignInView prompt={dropbox} error={null} onFinish={onFinish} onPick={noop} onBack={noop} />));
    const button = finish();
    expect(button.disabled).toBe(true);
    act(() => {
      button.click();
      button.closest("form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }));
    });
    expect(onFinish).not.toHaveBeenCalled();
  });

  it("is skipped by the D-pad while disabled", () => {
    act(() => root.render(<SignInView prompt={dropbox} error={null} onFinish={noop} onPick={noop} onBack={noop} />));
    press(document.activeElement!, "ArrowDown");
    expect(focused()).toBe("signin-code");
    press(document.activeElement!, "ArrowDown");
    expect(focused()).not.toBe("finish");
  });
});

describe("App: finishing a sign-in", () => {
  it("does not finish a late prompt after leaving Sign in", async () => {
    let answer!: (envelope: Envelope<SignInPrompt>) => void;
    const finish = vi.fn();
    const inner = fixtureBridge();
    const bridge: Bridge = {
      call<T>(command: ApiCommand, args: ApiArgs) {
        if (command === "setup" && args.finish) finish();
        if (command === "setup" && args["no-browser"]) {
          return new Promise<Envelope<T>>((resolve) => (answer = resolve as typeof answer));
        }
        return inner.call<T>(command, args);
      },
    };
    await openSignIn(bridge, "gdrive");
    press(document.activeElement!, "Escape");
    await act(async () => answer({ ok: true, command: "setup", data: { ...dropbox, service: "gdrive" } }));
    expect(finish).not.toHaveBeenCalled();
    expect(control("signin")).not.toBeNull();
  });

  it.each([false, true])("drops a late initial sign-in response (error: %s)", async (fails) => {
    let answer!: (envelope: Envelope<SignInPrompt>) => void;
    const inner = fixtureBridge();
    const bridge: Bridge = {
      call<T>(command: ApiCommand, args: ApiArgs) {
        if (command === "setup" && args.service === "gdrive" && args["no-browser"]) {
          return new Promise<Envelope<T>>((resolve) => (answer = resolve as typeof answer));
        }
        return inner.call<T>(command, args);
      },
    };
    await openSignIn(bridge, "gdrive");
    await act(async () => control("dropbox")!.click());
    expect(control("signin-code")).not.toBeNull();
    await act(async () => answer(fails
      ? { ok: false, command: "setup", error: { code: "io", message: "old attempt failed" } }
      : { ok: true, command: "setup", data: { ...dropbox, service: "gdrive" } }));
    expect(control("signin-code")).not.toBeNull();
    expect(host.textContent).not.toContain("old attempt failed");
    expect(host.textContent).not.toContain("Google Drive");
  });

  it("Dropbox: the typed code goes to setup --finish, then the panel says it is signed in", async () => {
    const { bridge, calls } = recording(async () => ({ ok: true, command: "setup", data: done }));
    await openSignIn(bridge, "dropbox");
    expect(calls).not.toContainEqual(["setup", expect.objectContaining({ finish: true })]);
    type(control("signin-code") as HTMLInputElement, "abc123");
    await act(async () => control("finish")!.click());
    expect(calls).toContainEqual(["setup", { service: "dropbox", finish: true, code: "abc123" }]);
    expect(host.textContent).toContain("Signed in");
  });

  // #73: the code field is disabled while the finish runs; focus must not jump to Back, where a
  // second or held A would leave the sign-in and drop its result.
  it.each(["signin-code", "finish"])("Dropbox: a second A on %s while finishing keeps the view and its result", async (id) => {
    let answer!: (envelope: Envelope<SetupData>) => void;
    const { bridge, calls } = recording(() => new Promise((resolve) => (answer = resolve)));
    await openSignIn(bridge, "dropbox");
    type(control("signin-code") as HTMLInputElement, "abc123");
    // Enter as a browser sends it: a keydown, then a click (a button) or a submit (the field).
    const enter = () => act(async () => {
      const el = document.activeElement as HTMLElement;
      const go = el.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
      if (!go) return;
      if (el instanceof HTMLButtonElement) el.click();
      else el.closest("form")?.requestSubmit();
    });
    act(() => control(id)!.focus());
    await enter();
    expect((control("signin-code") as HTMLInputElement).disabled).toBe(true);
    await enter();
    expect(calls.filter(([, args]) => args.finish)).toHaveLength(1);
    expect(control("signin-code")).not.toBeNull();
    await act(async () => answer({ ok: true, command: "setup", data: done }));
    expect(host.textContent).toContain("Signed in");
  });

  it("Dropbox: a refused code is shown and the code can be typed again", async () => {
    const { bridge } = recording(async () => ({
      ok: false, command: "setup", error: { code: "sign_in_failed", message: "Dropbox refused the code" },
    }));
    await openSignIn(bridge, "dropbox");
    type(control("signin-code") as HTMLInputElement, "wrong");
    await act(async () => control("finish")!.click());
    expect(host.textContent).toContain("Dropbox refused the code");
    expect((control("signin-code") as HTMLInputElement).disabled).toBe(false);
  });

  it("Google Drive: finishes by itself, and a failure offers Check again", async () => {
    let answer!: (envelope: Envelope<SetupData>) => void;
    const { bridge, calls } = recording(() => new Promise((resolve) => (answer = resolve)));
    await openSignIn(bridge, "gdrive");
    expect(calls).toContainEqual(["setup", { service: "gdrive", finish: true }]);
    expect(host.textContent).toContain("Waiting for you to finish on your phone");
    await act(async () => answer({ ok: false, command: "setup", error: { code: "sign_in_failed", message: "access_denied" } }));
    expect(host.textContent).toContain("access_denied");
    await act(async () => control("finish")!.click());
    expect(calls.filter(([, args]) => args.finish)).toHaveLength(2);
    await act(async () => answer({ ok: true, command: "setup", data: { ...done, service: "gdrive", server: "gdrive" } }));
    expect(host.textContent).toContain("Save Relay now keeps your saves in Google Drive");
  });

  it("an answer for a sign-in the person has left is dropped", async () => {
    let answer!: (envelope: Envelope<SetupData>) => void;
    const { bridge } = recording(() => new Promise((resolve) => (answer = resolve)));
    await openSignIn(bridge, "gdrive");
    press(document.activeElement!, "Escape");
    await act(async () => answer({ ok: true, command: "setup", data: done }));
    expect(host.textContent).not.toContain("Signed in");
    expect(control("gdrive")).not.toBeNull();
  });
});
