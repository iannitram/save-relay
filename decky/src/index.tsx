// The Game Mode shell: the shared panel owns every view and command through its Bridge.
import { callable, definePlugin } from "@decky/api";
import { Focusable, GamepadButton, PanelSection, staticClasses } from "@decky/ui";
import type { GamepadEvent } from "@decky/ui";
import { forwardRef, useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { App } from "panel/App";
import type { Envelope, HistoryData } from "panel/api";
import type { ApiArgs, ApiCommand, Bridge } from "panel/bridge";
import { deckyBridge, type RunBackend } from "./bridge.ts";
import { readLaunchOption, writeLaunchOption, type SteamLaunchOptionsApi } from "./launch-options.ts";
import { ControlContext, type ControlComponent, type ControlProps } from "../../panel/src/control.tsx";
import { FocusHostContext, markFocus, pressKey, type FocusHost } from "../../panel/src/focus.ts";
import {
  focusSteamNavNode,
  isSteamNavElement,
  shouldActivateControl,
  STEAM_FOCUS_CLASS,
  steamNavContainer,
  steamNavControl,
  type SteamNavHandle,
} from "./steam-nav.ts";
import panelTokens from "../../panel/src/tokens.css?inline";
import panelCss from "../../panel/src/app.css?inline";
import signInCss from "../../panel/src/signin.css?inline";
import atkinsonFont from "../../panel/src/fonts/AtkinsonHyperlegible-Regular.ttf?asset";
import jetBrainsFont from "../../panel/src/fonts/JetBrainsMono[wght].ttf?asset";

const run = callable<[command: ApiCommand, args: ApiArgs], string>("run");
const picture = callable<[game: string, entry: string], string | null>("picture");

function steamLaunchOptionsApi(): SteamLaunchOptionsApi | null {
  if (typeof SteamClient === "undefined" || !SteamClient.Apps) return null;
  return SteamClient.Apps;
}

// Reuse the panel stylesheet, scoped so its body/header/button rules never style Steam.
const scoped = (source: string) => source.replace(/\/\*[\s\S]*?\*\//g, "").replace(/([^{}]+)\{/g, (_, selectors: string) =>
  selectors.trim() === ":root, [data-theme=\"dark\"]"
    ? ".save-relay-decky, .save-relay-decky[data-theme=\"dark\"]{"
    : selectors.split(",").map((selector: string) => {
    const s = selector.trim();
    if (s.startsWith("@")) return s;
    if (s === ":root") return ".save-relay-decky";
    if (s === "[data-theme=\"light\"]") return ".save-relay-decky[data-theme=\"light\"]";
    return s === "body" ? ".save-relay-decky" : `.save-relay-decky ${s}`;
  }).join(",") + "{",
);
const css = scoped(panelTokens + panelCss + signInCss)
  .replace(/[^\s"')]*AtkinsonHyperlegible-Regular\.ttf/, atkinsonFont)
  .replace(/[^\s"')]*JetBrainsMono\[wght\]\.ttf/, jetBrainsFont) + `
.save-relay-decky .screen { min-height: 0; padding: 8px; }
.save-relay-decky header, .save-relay-decky footer, .save-relay-decky .row,
.save-relay-decky .entry, .save-relay-decky .signin { flex-wrap: wrap; gap: 12px; }
.save-relay-decky .btn { padding: 8px 12px; }
.save-relay-decky .row .name { min-width: 0; }
.save-relay-decky .cards { grid-template-columns: 1fr; }
.save-relay-decky .qr { width: 100%; max-width: 240px; height: auto; }
.save-relay-decky h1, .save-relay-decky .title, .save-relay-decky .heading { font-size: 20px; line-height: 26px; font-weight: 700; }
.save-relay-decky .body, .save-relay-decky .body-lg, .save-relay-decky .big, .save-relay-decky .label,
.save-relay-decky .row .name, .save-relay-decky .btn, .save-relay-decky .dialog p { font-size: 16px; line-height: 22px; }
.save-relay-decky .btn { min-height: 40px; }
.save-relay-decky .field { font-size: 16px; line-height: 22px; min-height: 40px; flex-basis: 100%; }
.save-relay-decky .signin-finish { gap: 12px; margin-top: 12px; }
.save-relay-decky .meta, .save-relay-decky .row .meta, .save-relay-decky .badge,
.save-relay-decky .qr-label, .save-relay-decky .address { font-size: 14px; line-height: 20px; }
.save-relay-decky .code { font-size: 28px; line-height: 34px; }
.save-relay-decky .dialog h2 { font-size: 20px; line-height: 26px; font-weight: 700; }
.save-relay-decky .save { flex-direction: column; align-items: stretch; }
.save-relay-decky .picture { width: 100%; height: auto; aspect-ratio: 16 / 9; }
.save-relay-decky .scrim { padding: 8px; }
.save-relay-decky .dialog { width: auto; max-width: 100%; padding: 12px; }
.save-relay-decky .dialog-actions { flex-wrap: wrap; }
.save-relay-decky .qr-box { width: 100%; height: auto; aspect-ratio: 1 / 1; }
.save-relay-decky .row { flex-direction: column; align-items: flex-start; }
.save-relay-decky .save-relay-nav > .choice-card { width: 100%; }
.save-relay-decky .banner { gap: 8px; padding: 8px 12px; font-size: 16px; line-height: 22px; overflow-wrap: anywhere; }
.save-relay-decky .banner-icon { width: 20px; height: 20px; margin-top: 1px; }
.save-relay-decky .choice-card { padding: 12px; }
.save-relay-decky .choice-place { font-size: 20px; line-height: 26px; }
.save-relay-decky .choice-eyebrow, .save-relay-decky .choice-facts { font-size: 14px; line-height: 20px; }
.save-relay-decky span.btn { box-sizing: border-box; }
.save-relay-decky .save-relay-focused > .btn,
.save-relay-decky .save-relay-focused > .choice-card,
.save-relay-decky .save-relay-focused > .ds-choice-card {
  outline: 6px solid var(--focus);
  outline-offset: 4px;
  background: var(--surface-focus);
}
.save-relay-decky .save-relay-focused > .btn-primary { background: var(--accent); }
.save-relay-decky .save-relay-focused > .btn-danger { background: var(--danger); }
`;

interface ControlNavEntry {
  el: HTMLDivElement | null;
  nav: { current: SteamNavHandle | null };
}

/** Mount the shared panel inside Decky, giving every control its own Steam navigation node. */
function DeckyPanel({ run, picture }: {
  run: RunBackend;
  picture: (game: string, entry: string) => Promise<string | null>;
}) {
  const root = useRef<HTMLDivElement>(null);
  const navNodes = useRef(new WeakMap<HTMLElement, ControlNavEntry>()).current;
  const steamNavActive = useRef(false);
  const withinPanel = useRef(false);
  const programmaticFocus = useRef(false);
  const modalOpener = useRef<string | null>(null);
  const returnToOpener = useRef(false);
  const userMoveListeners = useRef(new Set<() => void>()).current;
  // Bumped when a picture arrives, so the timeline draws it then (it does not wait for them).
  const [, setArrived] = useState(0);
  const { bridge, pictures } = useMemo(() => {
    const cli = deckyBridge(run);
    const pictures = new Map<string, string>();
    const bridge: Bridge = {
      async call<T>(command: ApiCommand, args: ApiArgs): Promise<Envelope<T>> {
        const envelope = await cli.call<T>(command, args);
        if (command === "history" && envelope.ok) {
          const history = envelope.data as HistoryData;
          for (const e of history.entries.filter((e) => e.card?.picture)) {
            const key = JSON.stringify([history.game, e.entry]);
            void picture(history.game, e.entry).catch(() => null).then((url) => {
              if (url) pictures.set(key, url);
              else pictures.delete(key);
              setArrived((n) => n + 1);
            });
          }
        }
        return envelope;
      },
      async getLaunchOption(appId: number): Promise<string> {
        const apps = steamLaunchOptionsApi();
        if (!apps) throw new Error("Steam app details are unavailable in this session.");
        return readLaunchOption(apps, appId);
      },
      async setLaunchOption(appId: number, text: string): Promise<void> {
        const apps = steamLaunchOptionsApi();
        if (!apps) throw new Error("Steam cannot set launch options in this session. Add games from Desktop Mode with Steam closed.");
        await writeLaunchOption(apps, appId, text);
      },
    };
    return { bridge, pictures };
  }, [run, picture]);

  useEffect(() => {
    const container = root.current;
    if (!container) return;
    const onFocusOut = (event: FocusEvent) => {
      // Leaving for an element outside the panel (e.g. Decky's header) clears our focus state;
      // a null relatedTarget means a focused control unmounted during a view transition.
      if (event.relatedTarget instanceof Node && !container.contains(event.relatedTarget)) {
        withinPanel.current = false;
        for (const el of container.querySelectorAll<HTMLElement>("[data-focused]")) {
          delete el.dataset.focused;
        }
      }
    };
    container.addEventListener("focusout", onFocusOut);
    return () => container.removeEventListener("focusout", onFocusOut);
  }, []);

  const hasSteamNav = (container: HTMLElement): boolean => {
    if (steamNavActive.current) return true;
    if (isSteamNavElement(container, null)) {
      steamNavActive.current = true;
      return true;
    }
    for (const btn of container.querySelectorAll<HTMLElement>("[data-focus]")) {
      const entry = navNodes.get(btn);
      if (entry && isSteamNavElement(entry.el, entry.nav.current)) {
        steamNavActive.current = true;
        return true;
      }
    }
    return false;
  };

  const button = (event: GamepadEvent) => {
    if (event.defaultPrevented) return;
    const keys: Partial<Record<GamepadButton, string>> = {
      [GamepadButton.DIR_UP]: "ArrowUp", [GamepadButton.DIR_DOWN]: "ArrowDown",
      [GamepadButton.DIR_LEFT]: "ArrowLeft", [GamepadButton.DIR_RIGHT]: "ArrowRight",
      [GamepadButton.CANCEL]: "Escape", [GamepadButton.OK]: "Enter",
    };
    const key = keys[event.detail.button];
    const container = root.current;
    if (!key || !container) return;
    if (key === "Escape") {
      returnToOpener.current = container.querySelector('[role="dialog"][aria-modal="true"]') !== null;
      if (!pressKey("Escape")) return;
      event.preventDefault();
      event.stopPropagation();
      return;
    }
    // Steam owns navigation outside dialogs and A (onActivate); modal D-pad movement stays
    // within the dialog regardless of Steam's spatial layout (#475).
    if (hasSteamNav(container)) {
      const modal = container.querySelector<HTMLElement>('[role="dialog"][aria-modal="true"]');
      if (modal && key.startsWith("Arrow")) {
        const controls = Array.from(modal.querySelectorAll<HTMLElement>(
          "[data-focus]:not([hidden]):not([disabled]):not([aria-hidden=true])",
        ));
        const active = container.ownerDocument.activeElement;
        const at = controls.findIndex((control) => {
          const entry = navNodes.get(control);
          return control === active || entry?.el === active;
        });
        const backwards = key === "ArrowUp" || key === "ArrowLeft";
        event.preventDefault();
        event.stopPropagation();
        const next = controls[Math.max(0, Math.min(controls.length - 1, at + (backwards ? -1 : 1)))];
        const entry = next && navNodes.get(next);
        if (entry) {
          // Explicit modal navigation is a user move, just like Steam's spatial navigation.
          focusSteamNavNode(entry.el, entry.nav.current);
          markFocus(next);
        }
      }
      return;
    }
    if (key === "Enter") {
      const active = container.ownerDocument.activeElement;
      const target = active instanceof HTMLElement && container.contains(active) && active.dataset.focus
        ? active : container.querySelector<HTMLElement>("[data-focus]:not([disabled])");
      if (!target) return;
      target.click();
    } else if (!pressKey(key)) return;
    event.preventDefault();
    event.stopPropagation();
  };
  const buttonRef = useRef(button);
  buttonRef.current = button;

  const focusHost = useMemo<FocusHost>(() => ({
    focus(el) {
      const container = root.current;
      if (returnToOpener.current && !container?.querySelector('[role="dialog"][aria-modal="true"]')) {
        el = Array.from(container?.querySelectorAll<HTMLElement>("[data-focus]:not([disabled])") ?? [])
          .find((control) => control.dataset.focus === modalOpener.current) ?? el;
      }
      const entry = navNodes.get(el);
      const active = steamNavActive.current
        || isSteamNavElement(entry?.el ?? null, entry?.nav.current ?? null)
        || (container !== null && isSteamNavElement(container, null));
      if (!active) return false;
      steamNavActive.current = true;
      // Do not steal Steam's focus from Decky's header on initial mount; once the user is inside
      // the panel, move Steam's focus to the target control's own <Focusable> node.
      if (!withinPanel.current) return true;
      if (entry) {
        programmaticFocus.current = true;
        try {
          focusSteamNavNode(entry.el, entry.nav.current);
          markFocus(el);
        } finally {
          programmaticFocus.current = false;
        }
      }
      return true;
    },
    onUserMove(listener) {
      userMoveListeners.add(listener);
      return () => { userMoveListeners.delete(listener); };
    },
  }), [navNodes, userMoveListeners]);

  const DeckyControl = useMemo<ControlComponent>(() => {
    return forwardRef<HTMLButtonElement, ControlProps>(function DeckyControl(props, forwardedRef) {
      const btnRef = useRef<HTMLButtonElement | null>(null);
      const nodeRef = useRef<HTMLDivElement | null>(null);
      const navRef = useRef<SteamNavHandle | null>(null);
      const holdsFocus = useRef(false);
      // A control that turns off while its own command runs keeps its node for as long as Steam's
      // focus is on it: without the node the focus would jump to another control, which a second
      // A would press (#896). `shouldActivateControl` drops A while it is off.
      const navigable = props["data-focus"] !== undefined && (!props.disabled || holdsFocus.current);

      const setButtonRef = (el: HTMLButtonElement | null) => {
        btnRef.current = el;
        if (typeof forwardedRef === "function") forwardedRef(el);
        else if (forwardedRef) forwardedRef.current = el;
      };

      useLayoutEffect(() => {
        const btn = btnRef.current;
        if (!btn || !navigable) return;
        const entry: ControlNavEntry = { el: nodeRef.current, nav: navRef };
        navNodes.set(btn, entry);
        return () => { navNodes.delete(btn); };
      }, [navigable]);

      if (!navigable) return <button {...props} ref={setButtonRef} />;

      return (
        <Focusable
          ref={nodeRef}
          className="save-relay-nav"
          focusClassName={STEAM_FOCUS_CLASS}
          noFocusRing
          {...steamNavControl}
          {...({ navRef } as Record<string, unknown>)}
          onButtonDown={(e: GamepadEvent) => buttonRef.current(e)}
          onActivate={(e: CustomEvent) => {
            const btn = btnRef.current;
            if (!btn || !shouldActivateControl(e, btn)) return;
            withinPanel.current = true;
            // A press is a user move too: a render it causes must not pull the focus elsewhere.
            for (const listener of userMoveListeners) listener();
            returnToOpener.current = false;
            if (!root.current?.querySelector('[role="dialog"][aria-modal="true"]')) {
              modalOpener.current = btn.dataset.focus ?? null;
            }
            e.preventDefault?.();
            e.stopPropagation?.();
            btn.click();
          }}
          onGamepadFocus={() => {
            holdsFocus.current = true;
            steamNavActive.current = true;
            withinPanel.current = true;
            markFocus(btnRef.current);
            if (!programmaticFocus.current) {
              returnToOpener.current = false;
              for (const listener of userMoveListeners) listener();
            }
          }}
          onGamepadBlur={() => {
            holdsFocus.current = false;
            if (btnRef.current) delete btnRef.current.dataset.focused;
          }}
        >
          <button {...props} ref={setButtonRef} />
        </Focusable>
      );
    });
  }, [navNodes, userMoveListeners]);

  return (
    <Focusable
      className="save-relay-decky"
      ref={root}
      onButtonDown={(e: GamepadEvent) => buttonRef.current(e)}
      noFocusRing
      {...steamNavContainer}
    >
      <style>{css}</style>
      <FocusHostContext.Provider value={focusHost}>
        <ControlContext.Provider value={DeckyControl}>
          <App bridge={bridge} pictureUrl={(game, entry) => pictures.get(JSON.stringify([game, entry])) ?? null} />
        </ControlContext.Provider>
      </FocusHostContext.Provider>
    </Focusable>
  );
}

export default definePlugin(() => ({
  name: "Save Relay",
  titleView: <div className={staticClasses.Title}>Save Relay</div>,
  content: <PanelSection><DeckyPanel run={run} picture={picture} /></PanelSection>,
  icon: <svg viewBox="0 0 24 24" width="1em" height="1em" fill="none" stroke="currentColor" strokeWidth="2" aria-label="Save Relay">
    <path d="M5 4h14v16H5zM8 4v6h8V4M8 20v-6h8v6" />
  </svg>,
}));
