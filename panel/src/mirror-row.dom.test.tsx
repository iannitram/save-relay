// @vitest-environment jsdom
// X9: the panel's row for the second cloud, and its place in the App.
import { act } from "react";
import { createRoot } from "react-dom/client";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { expect, it } from "vitest";
import type { Envelope } from "./api.ts";
import type { ApiArgs, ApiCommand, Bridge } from "./bridge.ts";
import { App } from "./App.tsx";
import { fixtureBridge } from "./fixtureBridge.ts";
import { MirrorRow, type MirrorStatus } from "./MirrorRow.tsx";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
const flush = async () => act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

const inSync: MirrorStatus = { primary: "dropbox", secondary: "gdrive", games: [{ game: "hades", verdict: "in_sync" }], pending: [] };
const behind: MirrorStatus = { ...inSync, pending: ["hades"] };

/** Enter as a browser sends it: a keydown, then a click if the focused element is a button. */
async function pressEnter() {
  const el = document.activeElement as HTMLElement;
  await act(async () => {
    const go = el.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true }));
    if (go && el instanceof HTMLButtonElement) el.click();
  });
  await flush();
}

async function mount(node: React.ReactElement) {
  const host = document.createElement("div");
  document.body.appendChild(host);
  const root = createRoot(host);
  await act(async () => root.render(node));
  await flush();
  return { host, done: () => { act(() => root.unmount()); host.remove(); } };
}

it("renders nothing when there is no second cloud", async () => {
  const { host, done } = await mount(<MirrorRow status={null} onSync={() => {}} />);
  expect(host.innerHTML).toBe("");
  done();
});

it("says both clouds are in sync, with no button", async () => {
  const { host, done } = await mount(<MirrorRow status={inSync} onSync={() => {}} />);
  expect(host.textContent).toContain("Dropbox and Google Drive are in sync");
  expect(host.querySelector("button")).toBeNull();
  done();
});

it("says which cloud is behind and how many games wait, and Sync now calls onSync once", async () => {
  let calls = 0;
  const { host, done } = await mount(<MirrorRow status={behind} onSync={() => { calls += 1; }} />);
  expect(host.textContent).toContain("Google Drive is behind");
  expect(host.textContent).toContain("1 game");
  const button = host.querySelector<HTMLButtonElement>('button[data-focus="mirror-sync"]')!;
  expect(button.textContent).toBe("Sync now");
  await act(async () => button.click());
  expect(calls).toBe(1);
  done();
});

it("shows Syncing and disables the button while busy", async () => {
  const { host, done } = await mount(<MirrorRow status={behind} busy onSync={() => {}} />);
  const button = host.querySelector<HTMLButtonElement>('button[data-focus="mirror-sync"]')!;
  expect(button.disabled).toBe(true);
  expect(host.textContent).toContain("Syncing");
  done();
});

function withMirror(answer: Envelope<MirrorStatus> | "fail"): Bridge {
  const base = fixtureBridge();
  return {
    async call<T>(command: ApiCommand, args: ApiArgs): Promise<Envelope<T>> {
      if ((command as string) === "mirror-status") {
        if (answer === "fail") throw new Error("no second cloud");
        return answer as unknown as Envelope<T>;
      }
      return base.call<T>(command, args);
    },
  };
}

it("the games view shows the row when the bridge answers mirror-status", async () => {
  const bridge = withMirror({ ok: true, command: "mirror-status", data: inSync } as Envelope<MirrorStatus>);
  const { host, done } = await mount(<App bridge={bridge} />);
  expect(host.textContent).toContain("Dropbox and Google Drive are in sync");
  done();
});

it("the games view shows no row, and no error, when mirror-status fails", async () => {
  const { host, done } = await mount(<App bridge={withMirror("fail")} />);
  expect(host.textContent).not.toContain("in sync");
  expect(host.textContent).not.toContain("no second cloud");
  done();
});

// #73 design pass: the row had no CSS rule, so the button's focus ring covered the line above it.
it("lays the row out with a gap that clears the button's focus ring (6px ring, 4px offset)", () => {
  const css = readFileSync(join(dirname(fileURLToPath(import.meta.url)), "app.css"), "utf8");
  const rule = /\n\.mirror-row \{([^}]*)\}/.exec(css)?.[1] ?? "";
  expect(rule).toContain("display: flex;");
  expect(rule).toContain("flex-wrap: wrap;");
  expect(rule).toContain("gap: var(--space-4);");
});

// #73: Sync now is disabled while it runs. A second or held A must stay a no-op, so focus may not
// move by itself to a control that A would press; the d-pad still brings it back.
it("a second A while Sync now runs opens nothing, and the d-pad still moves", async () => {
  const inner = withMirror({ ok: true, command: "mirror-status", data: behind } as Envelope<MirrorStatus>);
  const calls: string[] = [];
  let finish!: () => void;
  const bridge: Bridge = {
    call<T>(command: ApiCommand, args: ApiArgs): Promise<Envelope<T>> {
      calls.push(command);
      if (command === "mirror-sync") {
        return new Promise((resolve) => {
          finish = () => resolve({ ok: true, command, data: {} } as unknown as Envelope<T>);
        });
      }
      return inner.call<T>(command, args);
    },
  };
  const { host, done } = await mount(<App bridge={bridge} />);
  const button = host.querySelector<HTMLButtonElement>('button[data-focus="mirror-sync"]')!;
  act(() => button.focus());
  await pressEnter();
  expect(button.disabled).toBe(true);
  const before = calls.length;
  await pressEnter();
  expect(calls).toHaveLength(before);
  expect(host.querySelector("h1")?.textContent).toBe("Games");

  act(() => {
    document.activeElement!.dispatchEvent(new KeyboardEvent("keydown", { key: "ArrowDown", bubbles: true, cancelable: true }));
  });
  const active = document.activeElement as HTMLElement;
  expect(active.dataset.focus).toBe("game:celeste");
  expect(active.dataset.focused).toBe("");
  await act(async () => finish());
  done();
});
