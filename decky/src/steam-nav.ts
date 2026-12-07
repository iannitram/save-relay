// The Decky panel's place in Steam's navigation tree (#475).

/** Class Steam adds to the focused control's `<Focusable>` while it holds Steam's focus. */
export const STEAM_FOCUS_CLASS = "save-relay-focused";

/**
 * The panel's outer `<Focusable>` is a container in Steam's navigation tree, not a leaf: each
 * enabled panel control renders its own `<Focusable>` child (`steamNavControl`), so Steam's own
 * D-pad navigation moves directly between controls and A activates the focused one (#475).
 * Setting `focusableIfEmpty` (without `focusable`) lets Steam descend straight into the control
 * children whenever any exist, while keeping the container reachable if a view is momentarily
 * empty or busy. `focusable` and `focusableIfEmpty` are props of Steam's navigation tree that
 * `@decky/ui`'s `FocusableProps` type does not list; the panel draws its own ring (`noFocusRing`).
 */
export const steamNavContainer = { focusableIfEmpty: true } as Record<string, unknown>;

/** Props that make an individual panel control's `<Focusable>` a leaf node in Steam's nav tree. */
export const steamNavControl = { focusable: true } as Record<string, unknown>;

/** Subset of Steam's `CNavigationTreeNode` handle exposed via `<Focusable>`'s `navRef` prop. */
export interface SteamNavHandle {
  BTakeFocus?: (focusSource: number, button?: number) => unknown;
  TakeFocus?: (focusSource: number) => unknown;
}

/**
 * True when `<Focusable>` mounted as a real Steam navigation node (as in Big Picture / Game Mode),
 * rather than a plain `<div>` stub without a navigation tree.
 */
export function isSteamNavElement(el: HTMLElement | null, nav: SteamNavHandle | null): boolean {
  if (nav) return true;
  if (!el) return false;
  return el.hasAttribute("tabindex") || el.classList.contains("Focusable") || el.classList.contains("Panel");
}

/**
 * Move Steam's focus onto a control's `<Focusable>` node (never onto its inner plain `<button>`,
 * which sits outside Steam's nav tree and would make Steam treat focus as lost).
 */
export function focusSteamNavNode(el: HTMLElement | null, nav: SteamNavHandle | null): boolean {
  if (typeof nav?.BTakeFocus === "function") {
    nav.BTakeFocus(0, 0);
    return true;
  }
  if (typeof nav?.TakeFocus === "function") {
    nav.TakeFocus(0);
    return true;
  }
  if (el) {
    el.focus();
    return true;
  }
  return false;
}

/**
 * True when an `onActivate` event on a control's `<Focusable>` should click its inner `<button>`.
 * A pointer/touch `"click"` on the `<button>` itself already ran `onClick` before bubbling up.
 */
export function shouldActivateControl(event: Event | undefined, button: HTMLButtonElement): boolean {
  if (button.disabled) return false;
  if (event?.type === "click" && event.target instanceof Node && button.contains(event.target)) {
    return false;
  }
  return true;
}
