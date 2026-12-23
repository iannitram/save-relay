// @vitest-environment jsdom
// #475: Drive the Decky panel through a simulated Steam navigation tree where each control's
// <Focusable> is its own leaf node (Design (b)): Steam moves focus between <Focusable> nodes on
// D-pad presses, activates the focused node via onActivate on A, and delivers B through
// onButtonDown. DOM focus must stay on Steam's <Focusable> elements (never a plain <button>).
// Note: jsdom simulates Steam's tree; the real proof is on the device in Big Picture / Game Mode.
import { act, forwardRef, useEffect, useRef, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import answered from "../../panel/src/fixtures/answer.json";
import where from "../../panel/src/fixtures/where.json";
import status from "../../panel/src/fixtures/status-idle.json";
import conflict from "../../panel/src/fixtures/status-pending.json";
import held from "../../panel/src/fixtures/status-pending-held.json";
import history from "../../panel/src/fixtures/history.json";
import steamGames from "../../panel/src/fixtures/steam-games.json";
import setup from "../../panel/src/fixtures/setup-gdrive.json";
import type { GamepadEvent } from "@decky/ui";

interface MockNode {
  el: HTMLDivElement;
  props: Record<string, unknown>;
}

const sim = vi.hoisted(() => {
  const nodes = new Set<MockNode>();
  let focused: MockNode | null = null;
  let wrapper: MockNode | null = null;
  const run = vi.fn();
  const picture = vi.fn();

  function orderedLeaves(): MockNode[] {
    return Array.from(nodes)
      .filter((n) => n.props.focusable === true && n.el.isConnected)
      .sort((a, b) => (a.el.compareDocumentPosition(b.el) & Node.DOCUMENT_POSITION_FOLLOWING ? -1 : 1));
  }

  function focusNode(next: MockNode | null) {
    if (focused === next) return;
    const prev = focused;
    focused = next;
    if (prev && prev.el.isConnected) {
      prev.el.classList.remove("gpfocus", String(prev.props.focusClassName ?? ""));
      (prev.props.onGamepadBlur as ((e?: Event) => void) | undefined)?.();
    }
    if (next) {
      next.el.classList.add("gpfocus");
      if (next.props.focusClassName) next.el.classList.add(String(next.props.focusClassName));
      next.el.focus();
      (next.props.onGamepadFocus as ((e?: Event) => void) | undefined)?.();
    }
  }

  function reset() {
    nodes.clear();
    focused = null;
    wrapper = null;
    run.mockReset();
    picture.mockReset();
  }

  return {
    nodes,
    run,
    picture,
    get focused() { return focused; },
    set focused(n: MockNode | null) { focused = n; },
    get wrapper() { return wrapper; },
    set wrapper(n: MockNode | null) { wrapper = n; },
    orderedLeaves,
    focusNode,
    reset,
  };
});

vi.mock("@decky/api", () => ({
  callable: (method: string) => method === "run" ? sim.run : sim.picture,
  definePlugin: (factory: unknown) => factory,
}));

vi.mock("@decky/ui", () => ({
  PanelSection: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  staticClasses: { Title: "title" },
  GamepadButton: { OK: 1, CANCEL: 2, DIR_UP: 9, DIR_DOWN: 10, DIR_LEFT: 11, DIR_RIGHT: 12 },
  Focusable: forwardRef<HTMLDivElement, Record<string, unknown>>((props, forwardedRef) => {
    const elRef = useRef<HTMLDivElement | null>(null);
    const propsRef = useRef(props);
    propsRef.current = props;
    const nodeRef = useRef<MockNode | null>(null);

    const setRef = (el: HTMLDivElement | null) => {
      elRef.current = el;
      if (typeof forwardedRef === "function") forwardedRef(el);
      else if (forwardedRef) (forwardedRef as { current: HTMLDivElement | null }).current = el;
    };

    useEffect(() => {
      const el = elRef.current;
      if (!el) return;
      const node: MockNode = {
        el,
        get props() { return propsRef.current; },
      };
      nodeRef.current = node;
      sim.nodes.add(node);
      if (propsRef.current.className === "save-relay-decky") sim.wrapper = node;
      const navRef = propsRef.current.navRef as { current: unknown } | undefined;
      if (navRef) {
        navRef.current = {
          BTakeFocus: () => sim.focusNode(node),
        };
      }
      return () => {
        sim.nodes.delete(node);
        if (sim.focused === node) sim.focused = null;
        if (sim.wrapper === node) sim.wrapper = null;
        if (navRef) navRef.current = null;
      };
    }, []);

    const cls = [props.className as string | undefined, "Panel", props.focusable ? "Focusable" : ""].filter(Boolean).join(" ");
    return (
      <div
        ref={setRef}
        className={cls}
        tabIndex={-1}
        onClick={(e) => {
          // Steam's Focusable forwards clicks to onActivate when clicked.
          (propsRef.current.onActivate as ((ev: Event) => void) | undefined)?.(e.nativeEvent);
        }}
      >
        {props.children as ReactNode}
      </div>
    );
  }),
}));

import plugin from "./index.tsx";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const OK = 1, CANCEL = 2, DIR_UP = 9, DIR_DOWN = 10, DIR_LEFT = 11, DIR_RIGHT = 12;

let container: HTMLElement;
let headerBtn: HTMLButtonElement;
let root: Root;

beforeEach(() => {
  sim.reset();
  container = document.createElement("div");
  headerBtn = document.createElement("button");
  headerBtn.textContent = "Decky Header";
  document.body.appendChild(headerBtn);
  document.body.appendChild(container);
  root = createRoot(container);
  sim.run.mockImplementation(async (command: string, args: { game?: string; finish?: boolean }) => {
    // #447: after `setup --no-browser`, the panel calls `setup --finish`, which the CLI keeps
    // polling (Google) until the code is entered on the phone. Answer "still waiting" by never
    // resolving, so the QR stays on screen while waiting.
    if (command === "setup" && args.finish) return new Promise<string>(() => {});
    const fixture = command === "where" ? where
      : command === "history" ? history
      : command === "steam-games" ? steamGames
      : command === "setup" ? setup
      : { ...status, data: { ...status.data, game: args.game } };
    return JSON.stringify(fixture);
  });
  sim.picture.mockResolvedValue(null);
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
  headerBtn.remove();
  vi.unstubAllGlobals();
  vi.clearAllMocks();
});

async function settle() {
  for (let i = 0; i < 5; i++) {
    await act(async () => { await new Promise((r) => setTimeout(r, 0)); });
  }
}

/**
 * Simulate one Steam gamepad press against the currently focused nav node.
 * Mirrors Steam's tree: if a plain <button> stole DOM focus, Steam loses its node and drops the press.
 */
async function steamPress(button: number): Promise<GamepadEvent> {
  const event = new CustomEvent("vgp_onbuttondown", { detail: { button }, cancelable: true }) as GamepadEvent;
  await act(async () => {
    const current = sim.focused;
    if (!current) {
      // Pressing Down from Decky's header enters the first focusable control node.
      if (button === DIR_DOWN) sim.focusNode(sim.orderedLeaves()[0] ?? null);
      return;
    }
    // Assert the #475 invariant: DOM focus must stay on Steam's <Focusable> element, never <button>.
    expect(document.activeElement).toBe(current.el);

    (current.props.onButtonDown as ((e: GamepadEvent) => void) | undefined)?.(event);
    if (!event.cancelBubble && sim.wrapper && sim.wrapper !== current) {
      (sim.wrapper.props.onButtonDown as ((e: GamepadEvent) => void) | undefined)?.(event);
    }
    if (event.defaultPrevented) return;

    if (button === DIR_DOWN || button === DIR_UP || button === DIR_LEFT || button === DIR_RIGHT) {
      // An unconsumed modal direction escapes spatially, regardless of DOM adjacency.
      if (container.querySelector('[role="dialog"][aria-modal="true"]')) {
        sim.focusNode(null);
        headerBtn.focus();
        return;
      }
      const leaves = sim.orderedLeaves();
      const idx = leaves.indexOf(current);
      const next = button === DIR_DOWN || button === DIR_RIGHT ? leaves[idx + 1] : leaves[idx - 1];
      if (next) {
        sim.focusNode(next);
      } else if (button === DIR_UP) {
        // Past the top of the panel, Steam returns focus to Decky's header.
        sim.focusNode(null);
        headerBtn.focus();
      }
    } else if (button === OK) {
      const activate = new CustomEvent("vgp_onok", { cancelable: true });
      (current.props.onActivate as ((e: CustomEvent) => void) | undefined)?.(activate);
    }
  });
  await settle();
  return event;
}

const ringedFocusId = () => container.querySelector<HTMLElement>("[data-focused]")?.dataset.focus ?? null;
const steamFocusId = () => sim.focused?.el.querySelector<HTMLElement>("[data-focus]")?.dataset.focus ?? null;

async function checkModalDirections(cancel: string, confirm: string) {
  const dialog = container.querySelector('[role="dialog"][aria-modal="true"]')!;
  expect(dialog).not.toBeNull();
  expect(steamFocusId()).toBe(cancel);
  expect(sim.orderedLeaves().map((n) => n.el.querySelector<HTMLElement>("[data-focus]")?.dataset.focus))
    .toEqual([cancel, confirm]);
  // Exercise all four directions from both controls, including each clamped edge.
  for (const start of [cancel, confirm]) {
    for (const direction of [DIR_UP, DIR_LEFT, DIR_DOWN, DIR_RIGHT]) {
      await steamPress(start === cancel ? DIR_LEFT : DIR_RIGHT);
      expect(steamFocusId()).toBe(start);
      const event = await steamPress(direction);
      const expected = direction === DIR_UP || direction === DIR_LEFT ? cancel : confirm;
      expect(event.defaultPrevented).toBe(true);
      expect(event.cancelBubble).toBe(true);
      expect(steamFocusId()).toBe(expected);
      expect(ringedFocusId()).toBe(expected);
      expect(document.activeElement).toBe(sim.focused!.el);
      expect(dialog.contains(document.activeElement)).toBe(true);
      expect(document.activeElement).not.toBe(headerBtn);
    }
  }
}

describe("Steam navigation tree drives every panel control directly (#475, Design b)", () => {
  it("does not steal focus from Decky's header on mount, then walks every control with zero lost presses", async () => {
    headerBtn.focus();
    await act(async () => root.render(plugin().content!));
    await settle();
    expect(document.activeElement).toBe(headerBtn);
    expect(ringedFocusId()).toBeNull();

    // Down from Decky's header lands on the first game row.
    await steamPress(DIR_DOWN);
    expect(steamFocusId()).toBe("game:celeste");
    expect(ringedFocusId()).toBe("game:celeste");
    expect(document.activeElement).toBe(sim.focused!.el);

    // Every subsequent Down press advances one control all the way to the bottom.
    for (const expected of ["game:hades", "game:hollow-knight", "pending", "signin", "add-games"]) {
      await steamPress(DIR_DOWN);
      expect(steamFocusId()).toBe(expected);
      expect(ringedFocusId()).toBe(expected);
      expect(document.activeElement).toBe(sim.focused!.el);
    }

    // Walking back up reaches celeste, and one more Up returns to Decky's header without a stray ring.
    for (const expected of ["signin", "pending", "game:hollow-knight", "game:hades", "game:celeste"]) {
      await steamPress(DIR_UP);
      expect(steamFocusId()).toBe(expected);
      expect(ringedFocusId()).toBe(expected);
    }
    await steamPress(DIR_UP);
    expect(document.activeElement).toBe(headerBtn);
    expect(ringedFocusId()).toBeNull();
  });

  it("activates middle controls (Sign in -> Google Drive) via Steam onActivate and goes back with B", async () => {
    headerBtn.focus();
    await act(async () => root.render(plugin().content!));
    await settle();

    // Enter panel and walk down to Sign in…
    for (let i = 0; i < 5; i++) await steamPress(DIR_DOWN);
    expect(steamFocusId()).toBe("signin");

    // Press A: opens SignInView, Steam focus moves to Back's <Focusable>.
    await steamPress(OK);
    expect(container.querySelector("h1")?.textContent).toBe("Sign in");
    expect(steamFocusId()).toBe("back");
    expect(ringedFocusId()).toBe("back");

    // Down to Google Drive, A starts the sign-in exactly once (the start `setup`, not the
    // `setup --finish` the panel keeps polling while waiting).
    await steamPress(DIR_DOWN);
    expect(steamFocusId()).toBe("gdrive");
    await steamPress(OK);
    expect(sim.run.mock.calls.filter(([cmd, args]) => cmd === "setup" && !args.finish)).toEqual([
      ["setup", { service: "gdrive", "no-browser": true }],
    ]);
    expect(container.querySelector('svg[role="img"]')).not.toBeNull();

    // B returns to picker, second B returns to Games with focus on signin; B on Games passes through.
    const back1 = await steamPress(CANCEL);
    expect(back1.defaultPrevented).toBe(true);
    expect(container.querySelector("h1")?.textContent).toBe("Sign in");

    const back2 = await steamPress(CANCEL);
    expect(back2.defaultPrevented).toBe(true);
    expect(container.querySelector('[aria-label="Games"]')).not.toBeNull();
    expect(steamFocusId()).toBe("signin");

    const topB = await steamPress(CANCEL);
    expect(topB.defaultPrevented).toBe(false);
    expect(topB.cancelBubble).toBe(false);
  });

  it("keeps focus on Restore when a picture arrives late, and moves Steam focus into and out of ConfirmDialog", async () => {
    let finishPicture: (url: string) => void = () => {};
    sim.picture.mockReturnValue(new Promise<string>((resolve) => { finishPicture = resolve; }));

    headerBtn.focus();
    await act(async () => root.render(plugin().content!));
    await settle();

    // Enter panel -> Down to hades -> A opens TimelineView.
    await steamPress(DIR_DOWN);
    await steamPress(DIR_DOWN);
    expect(steamFocusId()).toBe("game:hades");
    await steamPress(OK);
    expect(steamFocusId()).toBe("back");

    // Move Down to first Restore button; a late picture arriving must not yank focus back to Back.
    const secondEntry = history.data.entries[1]!.entry;
    await steamPress(DIR_DOWN);
    expect(steamFocusId()).toBe(`restore:${secondEntry}`);
    await act(async () => finishPicture("data:image/png;base64,aW1hZ2U="));
    await settle();
    expect(steamFocusId()).toBe(`restore:${secondEntry}`);

    // Press A: ConfirmDialog opens, Steam focus moves to Cancel, background controls are not nav nodes.
    await steamPress(OK);
    expect(container.querySelector('[role="dialog"]')).not.toBeNull();
    expect(steamFocusId()).toBe("cancel");
    expect(sim.orderedLeaves().map((n) => n.el.querySelector<HTMLElement>("[data-focus]")?.dataset.focus)).toEqual([
      "cancel",
      "confirm",
    ]);

    await checkModalDirections("cancel", "confirm");

    // Press B: dialog closes, Steam focus returns to the entry's Restore button.
    await steamPress(CANCEL);
    expect(container.querySelector('[role="dialog"]')).toBeNull();
    expect(steamFocusId()).toBe(`restore:${secondEntry}`);
    expect(ringedFocusId()).toBe(`restore:${secondEntry}`);
  });

  it("contains every bulk confirmation direction and returns to Add all on B", async () => {
    headerBtn.focus();
    await act(async () => root.render(plugin().content!));
    await settle();
    for (let i = 0; i < 6; i++) await steamPress(DIR_DOWN);
    expect(steamFocusId()).toBe("add-games");
    await steamPress(OK);
    expect(steamFocusId()).toBe("back");
    await steamPress(DIR_DOWN);
    expect(steamFocusId()).toBe("add-all");
    await steamPress(OK);
    await checkModalDirections("bulk-cancel", "bulk-confirm");

    const back = await steamPress(CANCEL);
    expect(back.defaultPrevented).toBe(true);
    expect(container.querySelector('[role="dialog"]')).toBeNull();
    expect(steamFocusId()).toBe("add-all");
    expect(ringedFocusId()).toBe("add-all");
  });

  it("activates Restore dialog Cancel and Confirm with A after D-pad moves, preserving focus through a late picture", async () => {
    let finishPicture: (url: string) => void = () => {};
    sim.picture.mockReturnValue(new Promise<string>((resolve) => { finishPicture = resolve; }));
    headerBtn.focus();
    await act(async () => root.render(plugin().content!));
    await settle();
    await steamPress(DIR_DOWN);
    await steamPress(DIR_DOWN);
    await steamPress(OK);
    await steamPress(DIR_DOWN);
    const opener = steamFocusId();
    await steamPress(OK);
    await steamPress(DIR_RIGHT);
    await steamPress(DIR_LEFT);
    expect(steamFocusId()).toBe("cancel");
    await steamPress(OK);
    expect(container.querySelector('[role="dialog"]')).toBeNull();
    expect(sim.run.mock.calls.filter(([cmd]) => cmd === "restore")).toHaveLength(0);
    expect(steamFocusId()).toBe(opener);
    expect(ringedFocusId()).toBe(opener);
    expect(document.activeElement).toBe(sim.focused!.el);

    await steamPress(OK);
    await steamPress(DIR_RIGHT);
    expect(steamFocusId()).toBe("confirm");
    await act(async () => finishPicture("data:image/png;base64,aW1hZ2U="));
    await settle();
    expect(container.querySelector("img")).not.toBeNull();
    expect(steamFocusId()).toBe("confirm");
    expect(ringedFocusId()).toBe("confirm");
    expect(document.activeElement).toBe(sim.focused!.el);
    await steamPress(OK);
    expect(container.querySelector('[role="dialog"]')).toBeNull();
    expect(sim.run.mock.calls.filter(([cmd]) => cmd === "restore")).toHaveLength(1);
    expect(steamFocusId()).toBe(opener);
    expect(ringedFocusId()).toBe(opener);
    expect(document.activeElement).toBe(sim.focused!.el);
  });

  it("activates bulk dialog Cancel and Confirm with A after D-pad moves, running the bridge command once", async () => {
    let launchOption = "";
    const setLaunchOption = vi.fn((_appId: number, value: string) => { launchOption = value; });
    vi.stubGlobal("SteamClient", { Apps: {
      RegisterForAppDetails: (_appId: number, callback: (details: { strLaunchOptions: string }) => void) => {
        callback({ strLaunchOptions: launchOption });
        return { unregister() {} };
      },
      SetAppLaunchOptions: setLaunchOption,
    } });
    sim.run.mockImplementation(async (command: string) => JSON.stringify(
      command === "where" ? where : command === "steam-games" ? steamGames
        : { ok: true, command, data: { after: "save-relay wrap -- %command%" } },
    ));
    headerBtn.focus();
    await act(async () => root.render(plugin().content!));
    await settle();
    for (let i = 0; i < 6; i++) await steamPress(DIR_DOWN);
    await steamPress(OK);
    await steamPress(DIR_DOWN);
    await steamPress(OK);
    await steamPress(DIR_RIGHT);
    await steamPress(DIR_LEFT);
    expect(steamFocusId()).toBe("bulk-cancel");
    await steamPress(OK);
    expect(container.querySelector('[role="dialog"]')).toBeNull();
    expect(sim.run.mock.calls.filter(([cmd]) => cmd === "launch-option")).toHaveLength(0);
    expect(setLaunchOption).toHaveBeenCalledTimes(0);
    expect(steamFocusId()).toBe("back");
    expect(ringedFocusId()).toBe("back");
    expect(document.activeElement).toBe(sim.focused!.el);

    await steamPress(DIR_DOWN);
    await steamPress(OK);
    await steamPress(DIR_RIGHT);
    expect(steamFocusId()).toBe("bulk-confirm");
    expect(ringedFocusId()).toBe("bulk-confirm");
    await steamPress(OK);
    expect(container.querySelector('[role="dialog"]')).toBeNull();
    expect(sim.run.mock.calls.filter(([cmd]) => cmd === "launch-option")).toHaveLength(1);
    expect(setLaunchOption).toHaveBeenCalledTimes(1);
    expect(steamFocusId()).toBe("back");
    expect(ringedFocusId()).toBe("back");
    expect(document.activeElement).toBe(sim.focused!.el);
  });

  it("sends one command for two A presses on a choice or a sign-in service, and keeps Steam's focus there (#896)", async () => {
    for (const { pending, path, control, command } of [
      { pending: conflict, path: ["pending", "choice:hades"], control: "keep-server", command: "answer" },
      { pending: held, path: ["pending", "choice:celeste"], control: "wait", command: "answer" },
      { pending: held, path: ["pending", "choice:celeste"], control: "anyway", command: "answer" },
      { pending: status, path: ["signin"], control: "gdrive", command: "setup" },
      { pending: status, path: ["signin"], control: "dropbox", command: "setup" },
    ]) {
      let reply!: (text: string) => void;
      sim.run.mockReset();
      sim.run.mockImplementation((name: string, args: { game?: string }) => {
        if (name === command) return new Promise<string>((resolve) => { reply = resolve; });
        const fixture = name === "where" ? where
          : args.game === pending.data.game ? pending
          : { ...status, data: { ...status.data, game: args.game } };
        return Promise.resolve(JSON.stringify(fixture));
      });
      const sent = () => sim.run.mock.calls.filter(([name]) => name === command);
      headerBtn.focus();
      await act(async () => root.render(plugin().content!));
      await settle();
      for (const id of [...path, control]) {
        for (let i = 0; i < 9 && steamFocusId() !== id; i++) await steamPress(DIR_DOWN);
        expect(steamFocusId()).toBe(id);
        await steamPress(OK);
      }
      // The command runs: the second A changes nothing, and the control still holds the focus.
      await steamPress(OK);
      expect(sent(), control).toHaveLength(1);
      expect(container.querySelector<HTMLButtonElement>(`[data-focus="${control}"]`)!.disabled).toBe(true);
      expect(steamFocusId()).toBe(control);
      expect(ringedFocusId()).toBe(control);

      await act(async () => reply(JSON.stringify({
        ok: false, command, error: { code: "server_error", message: "It did not work" },
      })));
      await settle();
      expect(container.querySelector(".banner-danger")).not.toBeNull();
      expect(steamFocusId()).toBe(control);
      expect(ringedFocusId()).toBe(control);
      expect(document.activeElement).toBe(sim.focused!.el);
      await steamPress(OK);
      expect(sent(), control).toHaveLength(2);

      // An accepted answer keeps the control off, and one more A neither sends nor goes back.
      if (command === "answer") {
        await act(async () => reply(JSON.stringify(answered)));
        await settle();
        expect(container.querySelector(".banner-success")).not.toBeNull();
        expect(steamFocusId()).toBe(control);
        await steamPress(OK);
        expect(sent(), control).toHaveLength(2);
        expect(steamFocusId()).toBe(control);
      }

      // Steam can leave a control that is off, and B still goes back.
      await steamPress(DIR_UP);
      expect(steamFocusId()).not.toBe(control);
      expect(steamFocusId()).not.toBeNull();
      await steamPress(CANCEL);
      expect(container.querySelector(`[data-focus="${control}"]`)).toBeNull();

      await act(async () => root.unmount());
      sim.nodes.clear();
      sim.focused = null;
      sim.wrapper = null;
      root = createRoot(container);
    }
  });

  it("fires a pointer click on an inner button only once even when it bubbles to Focusable", async () => {
    await act(async () => root.render(plugin().content!));
    await settle();

    const celeste = container.querySelector<HTMLButtonElement>('[data-focus="game:celeste"]')!;
    await act(async () => celeste.click());
    await settle();
    expect(sim.run.mock.calls.filter(([cmd]) => cmd === "history")).toHaveLength(1);
  });
});
