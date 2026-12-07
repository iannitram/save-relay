// The Decky panel's place in Steam's navigation tree (#475).

/**
 * Steam delivers a button press only to the navigation node that holds its focus (or one
 * inside it), and the panel's controls are plain `<button>`s, which are not nodes in Steam's
 * navigation tree. So the wrapper is one node itself (#475): Steam's focus lands on it from
 * Decky's header, its `onButtonDown` turns the D-pad, A and B into the panel's own focus moves,
 * and a press the panel does not use (an edge of a list) is left to Steam, which moves on.
 * `focusable` and `focusableIfEmpty` are props of Steam's navigation tree that `@decky/ui`'s
 * `FocusableProps` type does not list; the panel draws its own ring, hence `noFocusRing`.
 */
export const steamNavNode = { focusable: true, focusableIfEmpty: true } as Record<string, unknown>;
