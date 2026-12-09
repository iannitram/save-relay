// Design tests for #477: disabled buttons (.btn, .btn-primary, .btn-danger) look unavailable with >= 3:1 contrast.
import { existsSync, readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

const files = ["./tokens.css", "./app.css"].map((f) => new URL(f, import.meta.url)).filter((u) => existsSync(u));
const css = Object.freeze(files.map((u) => readFileSync(u, "utf8").replace(/\/\*[\s\S]*?\*\//g, "")));
const tokens = css[0]!;
const app = css[css.length - 1]!;

/** Every declaration of the rules whose selector list holds `selector` (tokens.css, then app.css; later wins). */
function decls(selector: string, source: readonly string[] = css): Record<string, string> {
  const out: Record<string, string> = {};
  for (const text of source) {
    for (const m of text.matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
      if (!m[1]!.split(",").map((s) => s.trim().replace(/\s+/g, " ")).includes(selector)) continue;
      for (const d of m[2]!.split(";")) {
        const i = d.indexOf(":");
        if (i > 0) out[d.slice(0, i).trim()] = d.slice(i + 1).trim().replace(/\s+/g, " ");
      }
    }
  }
  return out;
}
const fill = (d: Record<string, string>) => d["background-color"] ?? d["background"];

/** Where the last rule naming `selector` starts in app.css. */
function at(selector: string): number {
  let last = -1;
  for (const m of app.matchAll(/([^{}]+)\{/g)) {
    if (m[1]!.split(",").map((s) => s.trim().replace(/\s+/g, " ")).includes(selector)) last = m.index!;
  }
  return last;
}

/** WCAG 2.x relative luminance of a #rrggbb hex color. */
function luminance(hex: string): number {
  const m = /^#([0-9a-f]{2})([0-9a-f]{2})([0-9a-f]{2})$/i.exec(hex.trim());
  if (!m) throw new Error(`Expected #rrggbb hex color, got ${hex}`);
  const [r, g, b] = [m[1]!, m[2]!, m[3]!].map((c) => {
    const s = parseInt(c, 16) / 255;
    return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * r! + 0.7152 * g! + 0.0722 * b!;
}

function contrastRatio(a: string, b: string): number {
  const l1 = luminance(a);
  const l2 = luminance(b);
  const [hi, lo] = l1 > l2 ? [l1, l2] : [l2, l1];
  return (hi + 0.05) / (lo + 0.05);
}

describe("disabled buttons (#477)", () => {
  it("mutes .btn, .btn-primary, and .btn-danger with shared tokens and default cursor", () => {
    for (const sel of [".btn:disabled", ".btn-primary:disabled", ".btn-danger:disabled"]) {
      const d = decls(sel);
      expect(d["color"], sel).toBe("var(--ink-muted)");
      expect(fill(d), sel).toBe("var(--surface)");
      expect(d["border-color"], sel).toBe("var(--border-subtle)");
      expect(d["outline"], sel).toBe("none");
      expect(d["cursor"], sel).toBe("default");
    }
  });

  it("places disabled rules after .btn-primary and .btn-danger so variant fills do not win", () => {
    expect(at(".btn-primary:disabled")).toBeGreaterThan(at(".btn-primary"));
    expect(at(".btn-danger:disabled")).toBeGreaterThan(at(".btn-danger"));
  });

  it("suppresses hover and focus rings on disabled buttons", () => {
    for (const base of [".btn", ".btn-primary", ".btn-danger"]) {
      for (const state of [":hover", ":focus-visible", "[data-focused]"]) {
        const sel = `${base}:disabled${state}`;
        const d = decls(sel);
        expect(d["color"], sel).toBe("var(--ink-muted)");
        expect(fill(d), sel).toBe("var(--surface)");
        expect(d["outline"], sel).toBe("none");
        if (state !== ":hover") {
          expect(at(sel), sel).toBeGreaterThan(at(`${base}${state}`));
        }
      }
    }
  });

  it("keeps at least 3:1 contrast against the panel background in dark and light themes", () => {
    const dark = decls('[data-theme="dark"]', [tokens]);
    const light = decls('[data-theme="light"]', [tokens]);
    expect(contrastRatio(dark["--ink-muted"]!, dark["--surface"]!)).toBeGreaterThanOrEqual(3);
    expect(contrastRatio(light["--ink-muted"]!, light["--surface"]!)).toBeGreaterThanOrEqual(3);
  });

  it("is not undone by Decky's scoped .btn overrides", () => {
    const decky = readFileSync(new URL("../../decky/src/index.tsx", import.meta.url), "utf8");
    const btnRules = [...decky.matchAll(/\.save-relay-decky\s+\.btn\s*\{([^}]*)\}/g)].map((m) => m[1]!);
    const joined = btnRules.join(";");
    for (const prop of ["color", "background", "background-color", "border-color", "outline", "cursor"]) {
      expect(joined).not.toMatch(new RegExp(`(^|;)\\s*${prop}\\s*:`, "i"));
    }
  });
});
