import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import {
  SOURCE_ORDER,
  SOURCE_REGISTRY,
  isSourceFilter,
  isSourceId,
  scopeLabel,
  sourceColorHex,
  sourceMeta,
} from "./sourceRegistry";

describe("source registry contract", () => {
  it("keeps display order, registry keys and metadata ids aligned", () => {
    expect(SOURCE_ORDER).toEqual(Object.keys(SOURCE_REGISTRY));
    expect(new Set(SOURCE_ORDER).size).toBe(SOURCE_ORDER.length);
    for (const id of SOURCE_ORDER) {
      const meta = SOURCE_REGISTRY[id];
      expect(meta.id).toBe(id);
      expect(meta.label.length).toBeGreaterThan(0);
      expect(meta.shortLabel.length).toBeGreaterThan(0);
    }
  });

  it("validates source filters and keeps labels/fallbacks stable", () => {
    expect(isSourceId("zcode")).toBe(true);
    expect(isSourceId("all")).toBe(false);
    expect(isSourceFilter("all")).toBe(true);
    expect(isSourceFilter("others")).toBe(true);
    expect(isSourceFilter("unknown")).toBe(false);
    expect(scopeLabel("all")).toBe("全部来源");
    expect(scopeLabel("zcode")).toBe("仅 zcode");
    expect(sourceMeta("unknown")).toBeNull();
    expect(sourceColorHex("unknown", "dark")).toBe("#8a8a8a");
    expect(sourceColorHex("unknown", "light")).toBe("#787670");
  });

  it("keeps registry hex colors in sync with CDS light/dark tokens", () => {
    const cssPath = fileURLToPath(new URL("../styles/cds-tokens.css", import.meta.url));
    const css = readFileSync(cssPath, "utf8");
    const [lightCss = "", darkCss = ""] = css.split(".dark {");
    for (const id of SOURCE_ORDER) {
      const meta = SOURCE_REGISTRY[id];
      const token = meta.colorVar.slice(4, -1);
      const light = lightCss.match(new RegExp(`${token}:\\s*(#[0-9a-fA-F]{6})`));
      const dark = darkCss.match(new RegExp(`${token}:\\s*(#[0-9a-fA-F]{6})`));
      expect(light?.[1].toLowerCase(), `${id} light token`).toBe(meta.hex.light.toLowerCase());
      expect(dark?.[1].toLowerCase(), `${id} dark token`).toBe(meta.hex.dark.toLowerCase());
    }
  });
});
