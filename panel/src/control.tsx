// Shared control injection point: the browser shell renders plain `<button>` elements; the Decky
// shell overrides this context so each control is its own Steam navigation node (#475).

import {
  createContext,
  forwardRef,
  useContext,
  type ButtonHTMLAttributes,
  type ComponentType,
  type RefAttributes,
} from "react";

export type ControlProps = ButtonHTMLAttributes<HTMLButtonElement> & {
  "data-focus"?: string;
};

export type ControlComponent = ComponentType<ControlProps & RefAttributes<HTMLButtonElement>>;

export const ControlContext = createContext<ControlComponent | null>(null);

/**
 * A focusable panel button. Uses `forwardRef` (object element type) so unrendered tree walkers
 * inspect its props directly without invoking hooks, and renders a plain `<button>` by default.
 */
export const Control = forwardRef<HTMLButtonElement, ControlProps>(function Control(props, ref) {
  const Custom = useContext(ControlContext);
  if (Custom) return <Custom {...props} ref={ref} />;
  return <button {...props} ref={ref} />;
});
