// @vitest-environment jsdom
import { act } from "react";
import { createRoot } from "react-dom/client";
import { expect, it } from "vitest";
import { App } from "./App.tsx";
import type { Envelope } from "./api.ts";
import type { ApiArgs, ApiCommand, Bridge } from "./bridge.ts";
import historyFx from "./fixtures/history.json";
import { fixtureBridge } from "./fixtureBridge.ts";
import { SlotPicker } from "./views.tsx";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
const flush = async () => act(async () => { await new Promise((resolve) => setTimeout(resolve, 0)); });

it("SlotPicker reports Default and each slot when pressed", async () => {
  const picked: (number | null)[] = [];
  const host = document.createElement("div");
  document.body.appendChild(host);
  const root = createRoot(host);
  await act(async () => root.render(<SlotPicker slot={null} onChange={(slot) => picked.push(slot)} />));
  await act(async () => host.querySelector<HTMLButtonElement>('button[data-focus="slot:3"]')!.click());
  await act(async () => host.querySelector<HTMLButtonElement>('button[data-focus="slot:default"]')!.click());
  expect(picked).toEqual([3, null]);
  expect(host.querySelector('button[data-focus="slot:default"]')!.getAttribute("aria-pressed")).toBe("true");
  act(() => root.unmount());
  host.remove();
});

it("App sends the chosen slot on status, history and restore, and reloads on change", async () => {
  const inner = fixtureBridge();
  const calls: [ApiCommand, ApiArgs][] = [];
  const bridge: Bridge = {
    async call<T>(command: ApiCommand, args: ApiArgs): Promise<Envelope<T>> {
      calls.push([command, args]);
      return inner.call<T>(command, args);
    },
  };
  const host = document.createElement("div");
  document.body.appendChild(host);
  const root = createRoot(host);
  const entry = (historyFx.data as { entries: { entry: string }[] }).entries[1]!.entry;
  try {
    await act(async () => root.render(<App bridge={bridge} />));
    await flush();
    await act(async () => host.querySelector<HTMLButtonElement>('button[data-focus="game:celeste"]')!.click());
    await flush();
    expect(calls.filter(([command]) => command === "history").at(-1)).toEqual([
      "history",
      { game: "celeste" },
    ]);

    await act(async () => host.querySelector<HTMLButtonElement>('button[data-focus="slot:3"]')!.click());
    await flush();
    expect(calls.filter(([command, args]) => command === "status" && args.game === "celeste").at(-1)).toEqual([
      "status",
      { game: "celeste", slot: 3 },
    ]);
    expect(calls.filter(([command]) => command === "history").at(-1)).toEqual([
      "history",
      { game: "celeste", slot: 3 },
    ]);

    await act(async () => host.querySelector<HTMLButtonElement>(`button[data-focus="restore:${entry}"]`)!.click());
    await act(async () => host.querySelector<HTMLButtonElement>('button[data-focus="confirm"]')!.click());
    await flush();
    expect(calls.filter(([command]) => command === "restore").at(-1)).toEqual([
      "restore",
      { game: "celeste", entry, slot: 3 },
    ]);
  } finally {
    act(() => root.unmount());
    host.remove();
  }
});

// #73 design pass: the buttons read "Default 1 2 … 10" with nothing saying what they pick.
it("SlotPicker shows what its buttons pick", async () => {
  const host = document.createElement("div");
  document.body.appendChild(host);
  const root = createRoot(host);
  await act(async () => root.render(<SlotPicker slot={null} onChange={() => {}} />));
  expect(host.querySelector('[role="group"] > p')?.textContent).toBe("Save slot");
  act(() => root.unmount());
  host.remove();
});
