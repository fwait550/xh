import { createSSRApp, h } from "vue";
import { renderToString } from "vue/server-renderer";
import { describe, expect, it } from "vitest";
import XSelect, {
  firstEnabledIndex,
  lastEnabledIndex,
  moveEnabledIndex,
  placeMenu,
  typeaheadIndex,
  type XSelectOption,
  type XSelectRect,
} from "./XSelect.vue";

const options: XSelectOption[] = [
  { value: "a", label: "Apple" },
  { value: "b", label: "Apricot", disabled: true },
  { value: "c", label: "Banana" },
  { value: "d", label: "Blueberry", disabled: true },
];

function rect(overrides: Partial<XSelectRect> = {}): XSelectRect {
  return {
    left: 100,
    top: 300,
    right: 220,
    bottom: 330,
    width: 120,
    ...overrides,
  };
}

describe("XSelect keyboard helpers", () => {
  it("finds enabled edges and skips disabled options without wrapping", () => {
    expect(firstEnabledIndex(options)).toBe(0);
    expect(lastEnabledIndex(options)).toBe(2);
    expect(moveEnabledIndex(options, -1, 1)).toBe(0);
    expect(moveEnabledIndex(options, -1, -1)).toBe(2);
    expect(moveEnabledIndex(options, 0, 1)).toBe(2);
    expect(moveEnabledIndex(options, 2, 1)).toBe(2);
    expect(moveEnabledIndex(options, 2, -1)).toBe(0);
    expect(moveEnabledIndex(options, 0, -1)).toBe(0);
    expect(moveEnabledIndex([], -1, 1)).toBe(-1);
    const allDisabled = options.map((option) => ({
      ...option,
      disabled: true,
    }));
    expect(firstEnabledIndex(allDisabled)).toBe(-1);
    expect(lastEnabledIndex(allDisabled)).toBe(-1);
    expect(moveEnabledIndex(allDisabled, 0, 1)).toBe(-1);
  });

  it("matches typeahead labels case-insensitively and skips disabled options", () => {
    const entries: XSelectOption[] = [
      { value: "apple", label: "Apple" },
      { value: "avocado", label: "Avocado", disabled: true },
      { value: "apricot", label: "Apricot" },
      { value: "banana", label: "Banana" },
      { value: "blueberry", label: "Blueberry" },
    ];
    expect(typeaheadIndex(entries, "AP")).toBe(0);
    expect(typeaheadIndex(entries, "ap", 0)).toBe(2);
    expect(typeaheadIndex(entries, "av")).toBe(-1);
    expect(typeaheadIndex(entries, "b", 2)).toBe(3);
    expect(typeaheadIndex(entries, "b", 3)).toBe(4);
    expect(typeaheadIndex(entries, "b", 4)).toBe(3);
    expect(typeaheadIndex(entries, "zz")).toBe(-1);
  });
});

describe("placeMenu", () => {
  it("opens below the trigger with viewport padding", () => {
    expect(
      placeMenu(
        rect(),
        { width: 160, height: 200 },
        { width: 800, height: 600 },
      ),
    ).toEqual({
      left: 100,
      top: 334,
      maxHeight: 258,
      minWidth: 120,
      maxWidth: 784,
      placement: "bottom",
    });
  });

  it("flips above when the menu does not fit below and more room is above", () => {
    expect(
      placeMenu(
        rect({ top: 360, bottom: 390 }),
        { width: 160, height: 200 },
        { width: 800, height: 600 },
      ),
    ).toEqual({
      left: 100,
      top: 156,
      maxHeight: 320,
      minWidth: 120,
      maxWidth: 784,
      placement: "top",
    });
  });

  it("stays below when the menu fits even if more space exists above", () => {
    const placed = placeMenu(
      rect({ top: 350, bottom: 380 }),
      { width: 160, height: 100 },
      { width: 800, height: 600 },
    );
    expect(placed.placement).toBe("bottom");
    expect(placed.top).toBe(384);
  });

  it("clamps horizontally and fits small screens without overflowing", () => {
    expect(
      placeMenu(
        rect({ left: 430, right: 490, width: 60 }),
        { width: 200, height: 220 },
        { width: 480, height: 600 },
      ),
    ).toMatchObject({ left: 272, minWidth: 60, maxWidth: 464 });

    expect(
      placeMenu(
        rect({ left: -20, right: 280, width: 300, top: 20, bottom: 50 }),
        { width: 400, height: 500 },
        { width: 240, height: 180 },
      ),
    ).toEqual({
      left: 8,
      top: 54,
      maxHeight: 118,
      minWidth: 224,
      maxWidth: 224,
      placement: "bottom",
    });
  });

  it("uses the trigger width as a minimum menu width", () => {
    const placed = placeMenu(
      rect({ left: 700, right: 820, width: 120 }),
      { width: 80, height: 120 },
      { width: 800, height: 600 },
    );
    expect(placed.left).toBe(672);
    expect(placed.minWidth).toBe(120);
  });
});

describe("XSelect rendering", () => {
  it("renders the selected label and forwards trigger attributes", async () => {
    const app = createSSRApp({
      render: () =>
        h(XSelect, {
          modelValue: "c",
          options,
          disabled: true,
          class: "custom-select",
          title: "Pick an option",
          "aria-label": "Fruit",
        }),
    });
    const html = await renderToString(app);
    const trigger = html.match(/<button[^>]*>/)?.[0] ?? "";
    expect(trigger).toContain('role="combobox"');
    expect(trigger).toContain('aria-haspopup="listbox"');
    expect(trigger).toContain('aria-expanded="false"');
    expect(trigger).toContain('aria-label="Fruit"');
    expect(trigger).toContain('title="Pick an option"');
    expect(trigger).toContain("custom-select");
    expect(trigger).toContain("disabled");
    expect(html).toContain(">Banana</span>");
    expect(html).not.toContain('role="option"');
  });

  it("falls back to the raw value when no option matches", async () => {
    const app = createSSRApp({
      render: () =>
        h(XSelect, { modelValue: "unknown", options, "aria-label": "Fruit" }),
    });
    const html = await renderToString(app);
    expect(html).toContain(">unknown</span>");
    expect(html).toContain('aria-expanded="false"');
    expect(html).not.toMatch(/<button[^>]*\bdisabled\b/);
  });
});
