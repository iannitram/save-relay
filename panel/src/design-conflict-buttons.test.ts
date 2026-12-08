// Locked test for #443: the two conflict cards line up their Keep buttons.
import { existsSync, readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

const files = ["./tokens.css", "./app.css"].map((f) => new URL(f, import.meta.url)).filter((u) => existsSync(u));
const css = Object.freeze(files.map((u) => readFileSync(u, "utf8").replace(/\/\*[\s\S]*?\*\//g, "")));

/** Every declaration of the rules whose selector list holds `selector` (tokens.css, then app.css; later wins). */
function decls(selector: string): Record<string, string> {
  const out: Record<string, string> = {};
  for (const text of css) {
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

describe("conflict cards line up (#443)", () => {
  it("stretches both cards to the row's height", () => {
    expect(decls(".cards")["align-items"]).toBe("stretch");
  });

  it("makes the choice card a column flex so its action can reach the bottom", () => {
    const d = decls(".choice-card");
    expect(d["display"]).toBe("flex");
    expect(d["flex-direction"]).toBe("column");
  });

  it("pins the choice action to the bottom of its card", () => {
    expect(decls(".choice-action")["margin-top"]).toBe("auto");
    expect(decls(".ds-choice-action")["margin-top"]).toBe("auto");
  });

  it("makes a plain card a column flex too", () => {
    const d = decls(".card");
    expect(d["display"]).toBe("flex");
    expect(d["flex-direction"]).toBe("column");
  });
});
