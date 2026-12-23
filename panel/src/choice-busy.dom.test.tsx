// @vitest-environment jsdom
// #896: the controls of a choice and a picked sign-in service are off while their command runs, so a
// second press sends nothing; a failed command makes them usable again. An accepted answer keeps the
// controls of that choice off until the person leaves it: a waiting launch reads the answer up to a
// second later, and another press would replace it.
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, expect, it } from "vitest";
import { App } from "./App.tsx";
import type { Envelope } from "./api.ts";
import type { ApiArgs, ApiCommand, Bridge } from "./bridge.ts";
import { fixtureBridge } from "./fixtureBridge.ts";
import answered from "./fixtures/answer.json";
import setup from "./fixtures/setup-dropbox.json";
import conflict from "./fixtures/status-pending.json";
import held from "./fixtures/status-pending-held.json";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

let host: HTMLElement;
let root: Root;
/** The replies owed, one per `command` sent, oldest first. */
let owed: ((reply: unknown) => void)[];
let sent: ApiArgs[];

/** The fixture bridge with `status` answering `status`, and `command` waiting for its reply. */
function waiting(command: ApiCommand, status?: typeof conflict | typeof held): Bridge {
  const inner = fixtureBridge();
  return {
    async call<T>(name: ApiCommand, args: ApiArgs): Promise<Envelope<T>> {
      if (name === command) {
        sent.push(args);
        return new Promise((resolve) => owed.push((reply) => resolve(reply as Envelope<T>)));
      }
      if (name === "status" && status && args.game === status.data.game) return status as unknown as Envelope<T>;
      return inner.call<T>(name, args);
    },
  };
}

beforeEach(() => {
  owed = [];
  sent = [];
  host = document.createElement("div");
  document.body.appendChild(host);
  root = createRoot(host);
});

afterEach(() => {
  act(() => root.unmount());
  host.remove();
});

const button = (focus: string) => {
  const el = host.querySelector<HTMLButtonElement>(`button[data-focus="${focus}"]`);
  if (!el) throw new Error(`no control data-focus="${focus}"`);
  return el;
};
/** Press each control in turn before React draws again, as two quick presses do. */
const press = (...ids: string[]) =>
  act(async () => {
    for (const el of ids.map(button)) el.click();
  });
const reply = (value: unknown) => act(async () => owed.shift()!(value));
const failed = (command: string) => ({
  ok: false,
  command,
  error: { code: "server_error", message: "It did not work" },
});

for (const { name, status, first, second } of [
  { name: "conflict", status: conflict, first: "keep-server", second: "keep-local" },
  { name: "held", status: held, first: "wait", second: "anyway" },
] as const) {
  it(`${name}: sends one answer for quick presses, and is usable again after a failure`, async () => {
    await act(async () => root.render(<App bridge={waiting("answer", status)} />));
    await press("pending");
    await press(`choice:${status.data.game}`);

    await press(first, first, second);
    expect(sent).toHaveLength(1);
    expect(button(first).disabled).toBe(true);
    expect(button(second).disabled).toBe(true);
    expect(button("back").disabled).toBe(false);

    await reply(failed("answer"));
    expect(host.querySelector(".banner-danger")?.textContent).toContain("It did not work");
    expect(button(first).disabled).toBe(false);
    expect(button(second).disabled).toBe(false);

    await press(second, second);
    expect(sent).toHaveLength(2);
    expect(host.querySelector(".banner-danger")).toBeNull();
    await reply(answered);
    expect(host.querySelector(".banner-success")?.textContent).toContain(answered.data.message);
  });

  it(`${name}: an accepted answer cannot be replaced until the choice is opened again`, async () => {
    await act(async () => root.render(<App bridge={waiting("answer", status)} />));
    await press("pending");
    await press(`choice:${status.data.game}`);

    await press(first);
    await reply(answered);
    expect(host.querySelector(".banner-success")?.textContent).toContain(answered.data.message);
    await press(second, first);
    expect(sent).toHaveLength(1);
    expect(button(first).disabled).toBe(true);
    expect(button(second).disabled).toBe(true);
    expect(button("back").disabled).toBe(false);

    // The choice can still be pending (a late answer that did not settle it): opened again, it works.
    await press("back");
    await press(`choice:${status.data.game}`);
    expect(button(first).disabled).toBe(false);
    await press(second);
    expect(sent).toHaveLength(2);

    // Left and opened again before the reply: the reply counts for the choice now shown.
    await press("back");
    await press(`choice:${status.data.game}`);
    await reply(answered);
    await press(first);
    expect(sent).toHaveLength(2);
    expect(button(first).disabled).toBe(true);
  });
}

it("sign-in: starts one sign-in for quick presses, and is usable again after a failure", async () => {
  await act(async () => root.render(<App bridge={waiting("setup")} />));
  await press("signin");

  await press("dropbox", "dropbox");
  expect(sent).toEqual([{ service: "dropbox", "no-browser": true }]);
  expect(button("dropbox").disabled).toBe(true);
  // The other service can still be picked, and takes over (signin-finish.dom.test.tsx).
  expect(button("gdrive").disabled).toBe(false);
  expect(button("back").disabled).toBe(false);

  await reply(failed("setup"));
  expect(host.querySelector(".banner-danger")?.textContent).toContain("It did not work");
  expect(button("dropbox").disabled).toBe(false);

  await press("dropbox", "dropbox");
  expect(sent).toHaveLength(2);
  await reply(setup);
  expect(host.querySelector(".qr")).not.toBeNull();

  // Back to the pick: it can be used again.
  await press("back");
  expect(button("dropbox").disabled).toBe(false);
});
