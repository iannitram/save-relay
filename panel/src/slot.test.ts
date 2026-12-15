import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";
import { SLOTS, slotArgs, type Slot } from "./slot.ts";
import { SlotPicker } from "./views.tsx";
import { choose, restore } from "./actions.ts";
import type { ApiArgs, ApiCommand, Bridge } from "./bridge.ts";
import type { Envelope } from "./api.ts";
import answerFx from "./fixtures/answer.json";
import pullPulled from "./fixtures/pull-pulled.json";
import restoreFx from "./fixtures/restore.json";

function fake(reply: unknown) {
  const calls: [ApiCommand, ApiArgs][] = [];
  const bridge: Bridge = {
    async call<T>(command: ApiCommand, args: ApiArgs) {
      calls.push([command, args]);
      return reply as Envelope<T>;
    },
  };
  return { bridge, calls };
}

describe("slotArgs", () => {
  it("lists the ten slots in order", () => {
    expect(SLOTS).toEqual([1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
  });

  it("omits slot when none is chosen", () => {
    expect(slotArgs(null)).toEqual({});
  });

  it("passes the chosen slot number", () => {
    expect(slotArgs(3)).toEqual({ slot: 3 });
  });
});

describe("SlotPicker", () => {
  it("renders Default and the ten slots as accessible buttons", () => {
    const html = renderToStaticMarkup(
      createElement(SlotPicker, { slot: null, onChange: () => undefined }),
    );
    expect(html).toContain('role="group"');
    expect(html).toContain('aria-label="Save slot"');
    const labels = [...html.matchAll(/<button\b[^>]*>([^<]*)<\/button>/g)].map((m) => m[1]);
    expect(labels).toEqual(["Default", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10"]);
    expect(html).toContain('data-focus="slot:default"');
    expect(html).toContain('data-focus="slot:10"');
    expect(html).toContain('aria-pressed="true"');
  });

  it("marks only the chosen slot as pressed", () => {
    const html = renderToStaticMarkup(
      createElement(SlotPicker, { slot: 4, onChange: () => undefined }),
    );
    expect([...html.matchAll(/aria-pressed="true"/g)]).toHaveLength(1);
    expect(html).toMatch(/data-focus="slot:4"[^>]*aria-pressed="true"/);
  });

  it("passes the slot to restore, answer and pull", async () => {
    const restored = fake(restoreFx);
    await restore(restored.bridge, "celeste", "e1", 3);
    expect(restored.calls).toEqual([["restore", { game: "celeste", entry: "e1", slot: 3 }]]);

    const answered = fake(answerFx);
    await choose(answered.bridge, { game: "hades", pending: true }, "keep_server", 2);
    expect(answered.calls).toEqual([
      ["answer", { game: "hades", answer: "keep-server", slot: 2 }],
    ]);

    const pulled = fake(pullPulled);
    await choose(pulled.bridge, { game: "celeste", pending: false }, "play_anyway", 7 as Slot);
    expect(pulled.calls).toEqual([
      ["pull", { game: "celeste", anyway: true, slot: 7 }],
    ]);
  });
});
