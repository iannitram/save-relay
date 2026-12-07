// @vitest-environment jsdom
// #475: Steam sends a button press only to the navigation node that holds its focus, and plain
// <button>s are not nodes. Each enabled panel control renders its own <Focusable> leaf node
// inside a container <Focusable>, with noFocusRing so the panel draws its own ring. The real
// proof is on the device in Big Picture / Game Mode; this pins the props that wire the tree.
import { act, forwardRef, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, expect, it, vi } from "vitest";
import where from "../../panel/src/fixtures/where.json";
import status from "../../panel/src/fixtures/status-idle.json";
import steamGames from "../../panel/src/fixtures/steam-games.json";

const seen = vi.hoisted(() => ({
  calls: [] as Record<string, unknown>[],
  run: vi.fn(),
}));
vi.mock("@decky/api", () => ({
  callable: (method: string) => method === "run" ? seen.run : vi.fn(async () => null),
  definePlugin: (factory: unknown) => factory,
}));
vi.mock("@decky/ui", () => ({
  PanelSection: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  staticClasses: { Title: "title" },
  GamepadButton: { OK: 1, CANCEL: 2, DIR_UP: 9, DIR_DOWN: 10, DIR_LEFT: 11, DIR_RIGHT: 12 },
  Focusable: forwardRef<HTMLDivElement, Record<string, unknown>>((props, ref) => {
    seen.calls.push(props);
    return <div className={props.className as string} ref={ref}>{props.children as ReactNode}</div>;
  }),
}));
import plugin from "./index.tsx";
import { STEAM_FOCUS_CLASS, steamNavContainer, steamNavControl } from "./steam-nav.ts";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
const container = document.createElement("div");
document.body.appendChild(container);
const root = createRoot(container);
afterEach(() => {
  act(() => root.unmount());
  seen.calls.length = 0;
  seen.run.mockReset();
});

async function settle() {
  for (let i = 0; i < 4; i++) {
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
  }
}

it("renders the wrapper as a container node and every enabled control as its own Steam nav node", async () => {
  seen.run.mockImplementation(async (command: string, args: { game?: string }) => {
    const fixture = command === "where" ? where
      : command === "steam-games" ? steamGames
      : { ...status, data: { ...status.data, game: args.game } };
    return JSON.stringify(fixture);
  });

  await act(async () => root.render(plugin().content!));
  await settle();

  const wrappers = seen.calls.filter((p) => p.className === "save-relay-decky");
  const lastWrapper = wrappers[wrappers.length - 1];
  expect(lastWrapper).toBeDefined();
  expect(lastWrapper!.focusable).toBeUndefined();
  expect(lastWrapper!.focusableIfEmpty).toBe(true);
  expect(lastWrapper!.noFocusRing).toBe(true);
  expect(typeof lastWrapper!.onButtonDown).toBe("function");

  const controlButtons = container.querySelectorAll<HTMLButtonElement>("[data-focus]:not([disabled])");
  expect(controlButtons.length).toBeGreaterThanOrEqual(6);
  for (const btn of controlButtons) {
    expect(btn.parentElement?.className).toBe("save-relay-nav");
  }

  const controlCalls = seen.calls.filter((p) => p.className === "save-relay-nav");
  expect(controlCalls.length).toBeGreaterThanOrEqual(controlButtons.length);
  for (const props of controlCalls.slice(-controlButtons.length)) {
    expect(props.focusable).toBe(true);
    expect(props.noFocusRing).toBe(true);
    expect(props.focusClassName).toBe(STEAM_FOCUS_CLASS);
    expect(typeof props.onActivate).toBe("function");
    expect(typeof props.onGamepadFocus).toBe("function");
    expect(typeof props.onGamepadBlur).toBe("function");
    expect(typeof props.onButtonDown).toBe("function");
  }

  expect(steamNavContainer).toEqual({ focusableIfEmpty: true });
  expect(steamNavControl).toEqual({ focusable: true });

  // Open Add games: disabled controls (no known saves folder) must not be Steam nav nodes.
  await act(async () => container.querySelector<HTMLButtonElement>('[data-focus="add-games"]')!.click());
  await settle();
  const disabledGame = container.querySelector<HTMLButtonElement>('[data-focus="steam-game:44"]')!;
  expect(disabledGame.disabled).toBe(true);
  expect(disabledGame.parentElement?.className).not.toBe("save-relay-nav");
  const enabledGame = container.querySelector<HTMLButtonElement>('[data-focus="steam-game:42"]')!;
  expect(enabledGame.disabled).toBe(false);
  expect(enabledGame.parentElement?.className).toBe("save-relay-nav");
});
