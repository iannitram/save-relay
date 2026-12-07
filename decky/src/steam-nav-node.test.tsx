// @vitest-environment jsdom
// #475: Steam sends a button press only to the navigation node that holds its focus, and the
// panel's plain <button>s are not nodes. The wrapper must be one, or the D-pad and A never reach
// onButtonDown in Big Picture or Game Mode (calling onButtonDown directly, as the older tests do,
// cannot show this). The proof on a device is in the PR; this pins the props that make it so.
import { act, forwardRef, type ReactNode } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, expect, it, vi } from "vitest";
import where from "../../panel/src/fixtures/where.json";

const seen = vi.hoisted(() => ({ props: undefined as undefined | Record<string, unknown> }));
vi.mock("@decky/api", () => ({
  callable: () => vi.fn(async () => JSON.stringify(where)),
  definePlugin: (factory: unknown) => factory,
}));
vi.mock("@decky/ui", () => ({
  PanelSection: ({ children }: { children: ReactNode }) => <div>{children}</div>,
  staticClasses: { Title: "title" },
  GamepadButton: { OK: 1, CANCEL: 2, DIR_UP: 9, DIR_DOWN: 10, DIR_LEFT: 11, DIR_RIGHT: 12 },
  Focusable: forwardRef<HTMLDivElement, Record<string, unknown>>((props, ref) => {
    seen.props = props;
    return <div className={props.className as string} ref={ref}>{props.children as ReactNode}</div>;
  }),
}));
import plugin from "./index.tsx";
import { steamNavNode } from "./steam-nav.ts";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
const container = document.createElement("div");
document.body.appendChild(container);
const root = createRoot(container);
afterEach(() => act(() => root.unmount()));

it("the panel's wrapper is a Steam navigation node without Steam's own ring", async () => {
  await act(async () => root.render(plugin().content!));
  expect(seen.props).toBeDefined();
  expect(seen.props!.focusable).toBe(true);
  expect(seen.props!.focusableIfEmpty).toBe(true);
  expect(seen.props!.noFocusRing).toBe(true);
  expect(typeof seen.props!.onButtonDown).toBe("function");
  expect(steamNavNode).toEqual({ focusable: true, focusableIfEmpty: true });
});
