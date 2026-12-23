import { describe, expect, it } from "vitest";
import {
  MAX_LANES,
  buildTree,
  isJumpableNode,
  nodeKey,
  nodeKind,
  normalizeText,
  searchTerms,
  summarizeNode,
} from "./tree";

const graphNodes = [
  { id: "start", parent: null, kind: "user", label: "start" },
  { id: "read", parent: "start", kind: "tool", label: "read" },
  { id: "old", parent: "read", kind: "assistant", label: "old" },
  { id: "new", parent: "read", kind: "user", label: "new" },
  { id: "reply", parent: "new", kind: "assistant", label: "reply" },
];

const ids = (rows: ReturnType<typeof buildTree>) =>
  rows.map((row) => row.node.id);

describe("buildTree", () => {
  it("keeps a single chain aligned without fork indentation", () => {
    const nodes = [
      { id: "a", parent: null, kind: "user", label: "one" },
      { id: "b", parent: "a", kind: "assistant", label: "two" },
      { id: "c", parent: "b", kind: "tool", label: "three" },
    ];
    const rows = buildTree(nodes, { active: "c" });
    expect(ids(rows)).toEqual(["a", "b", "c"]);
    expect(rows.map((row) => row.lanes)).toEqual([[], [], []]);
    expect(rows.map((row) => row.fork)).toEqual([false, false, false]);
    expect(rows.map((row) => row.parent)).toEqual([null, 0, 1]);
    expect(rows.map((row) => row.level)).toEqual([1, 2, 3]);
    expect(rows.map((row) => row.active)).toEqual([true, true, true]);
    expect(rows.map((row) => row.current)).toEqual([false, false, true]);
  });

  it("puts the active branch first and only forks add lanes", () => {
    const rows = buildTree(graphNodes, { active: "reply" });
    expect(ids(rows)).toEqual(["start", "read", "new", "reply", "old"]);
    expect(rows.map((row) => row.active)).toEqual([
      true,
      true,
      true,
      true,
      false,
    ]);
    expect(rows.map((row) => row.current)).toEqual([
      false,
      false,
      false,
      true,
      false,
    ]);
    expect(rows.map((row) => row.fork)).toEqual([
      false,
      false,
      true,
      false,
      true,
    ]);
    expect(rows.map((row) => row.last)).toEqual([
      true,
      true,
      false,
      true,
      true,
    ]);
    expect(rows.map((row) => row.lanes)).toEqual([[], [], [], [true], []]);
    expect(rows.map((row) => row.level)).toEqual([1, 2, 3, 4, 3]);
    expect(rows.map((row) => row.parent)).toEqual([null, 0, 1, 3, 1]);
    const newRow = rows.find((row) => row.node.id === "new")!;
    const oldRow = rows.find((row) => row.node.id === "old")!;
    expect(newRow.hasChildren).toBe(true);
    expect(oldRow.hasChildren).toBe(false);
  });

  it("keeps original order when there is no active node", () => {
    const rows = buildTree(graphNodes, { active: null });
    expect(ids(rows)).toEqual(["start", "read", "old", "new", "reply"]);
    expect(rows.every((row) => !row.active && !row.current)).toBe(true);
  });

  it("folds descendants but keeps branches reachable by keyboard", () => {
    const rows = buildTree(graphNodes, {
      active: "reply",
      folded: new Set(["new"]),
    });
    expect(ids(rows)).toEqual(["start", "read", "new", "old"]);
    const newRow = rows.find((row) => row.node.id === "new")!;
    expect(newRow.folded).toBe(true);
    expect(newRow.hasChildren).toBe(true);
    expect(newRow.last).toBe(false);
    expect(rows.find((row) => row.node.id === "old")!.fork).toBe(true);

    const parentFold = buildTree(graphNodes, {
      active: "reply",
      folded: new Set(["read"]),
    });
    expect(ids(parentFold)).toEqual(["start", "read"]);
    expect(parentFold[1].folded).toBe(true);

    // Folding a leaf is ignored.
    const leafFold = buildTree(graphNodes, {
      active: "reply",
      folded: new Set(["reply"]),
    });
    expect(ids(leafFold)).toEqual(["start", "read", "new", "reply", "old"]);
    expect(leafFold.find((row) => row.node.id === "reply")!.folded).toBe(false);
  });

  it("matches all search terms against kind and the original label", () => {
    const rows = buildTree(graphNodes, { query: "TOOL read" });
    expect(ids(rows)).toEqual(["read"]);
    expect(rows[0].parent).toBeNull();
    expect(rows[0].level).toBe(1);
    expect(buildTree(graphNodes, { query: "tool new" })).toEqual([]);
    expect(buildTree(graphNodes, { query: "  USER   start  " })).toHaveLength(
      1,
    );

    const assistant = [
      {
        id: "code",
        parent: null,
        kind: "assistant",
        label: "intro\n```js\nconst needle = 1\n```\n",
      },
    ];
    expect(buildTree(assistant, { query: "needle" })).toHaveLength(1);
    expect(buildTree(assistant, { query: "intro" })).toHaveLength(1);
    expect(summarizeNode(assistant[0])).toBe("intro");
  });

  it("lifts matching descendants under their nearest matching ancestor", () => {
    const nodes = [
      { id: "root", parent: null, kind: "user", label: "root alpha" },
      { id: "mid", parent: "root", kind: "assistant", label: "middle beta" },
      { id: "leaf", parent: "mid", kind: "assistant", label: "leaf alpha" },
      { id: "other", parent: "root", kind: "user", label: "other alpha" },
    ];
    const rows = buildTree(nodes, { query: "alpha" });
    expect(ids(rows)).toEqual(["root", "leaf", "other"]);
    expect(rows.map((row) => row.parent)).toEqual([null, 0, 0]);
    expect(rows.map((row) => row.level)).toEqual([1, 2, 2]);
    const root = rows.find((row) => row.node.id === "root")!;
    const leaf = rows.find((row) => row.node.id === "leaf")!;
    const other = rows.find((row) => row.node.id === "other")!;
    expect(root.hasChildren).toBe(true);
    expect(root.fork).toBe(false);
    expect(root.last).toBe(true);
    expect(leaf.hasChildren).toBe(false);
    expect(leaf.fork).toBe(true);
    expect(leaf.last).toBe(false);
    expect(leaf.lanes).toEqual([]);
    expect(other.fork).toBe(true);
    expect(other.last).toBe(true);
    expect(other.lanes).toEqual([]);
  });

  it("prioritizes the active match while searching and still allows folding", () => {
    const nodes = [
      { id: "a", parent: null, kind: "user", label: "alpha one" },
      { id: "b", parent: null, kind: "user", label: "alpha two" },
      { id: "b1", parent: "b", kind: "assistant", label: "alpha three" },
    ];
    const rows = buildTree(nodes, { active: "b1", query: "alpha" });
    expect(ids(rows)).toEqual(["b", "b1", "a"]);
    expect(rows[0].active).toBe(true);
    expect(rows[0].folded).toBe(false);
    expect(rows[1].current).toBe(true);
    expect(rows[1].lanes).toEqual([true]);
    expect(rows[2].lanes).toEqual([]);

    const folded = buildTree(nodes, {
      active: "b1",
      query: "alpha",
      folded: new Set(["b"]),
    });
    expect(ids(folded)).toEqual(["b", "a"]);
    expect(folded[0].folded).toBe(true);
  });

  it("handles a ten-thousand-node chain without recursion", () => {
    const nodes = Array.from({ length: 10000 }, (_, i) => ({
      id: `n${i}`,
      parent: i === 0 ? null : `n${i - 1}`,
      kind: i % 2 ? "assistant" : "user",
      label: `message ${i}`,
    }));
    const rows = buildTree(nodes, { active: "n9999" });
    expect(rows).toHaveLength(10000);
    expect(rows[0].node.id).toBe("n0");
    expect(rows[9999].node.id).toBe("n9999");
    expect(rows[9999].current).toBe(true);
    expect(rows[9999].level).toBe(10000);

    const matched = buildTree(nodes, {
      active: "n9999",
      query: "message 9999",
    });
    expect(ids(matched)).toEqual(["n9999"]);
  });

  it("computes nested fork lanes and bounds deep indentation", () => {
    const nodes = [
      { id: "a", parent: null, kind: "user", label: "a" },
      { id: "b", parent: null, kind: "user", label: "b" },
      { id: "a1", parent: "a", kind: "user", label: "a1" },
      { id: "b1", parent: "b", kind: "user", label: "b1" },
      { id: "b2", parent: "b", kind: "user", label: "b2" },
    ];
    const rows = buildTree(nodes, { active: "b2" });
    expect(ids(rows)).toEqual(["b", "b2", "b1", "a", "a1"]);
    const byId = Object.fromEntries(rows.map((row) => [row.node.id, row]));
    expect(byId.b.lanes).toEqual([]);
    expect(byId.b.fork).toBe(true);
    expect(byId.b.last).toBe(false);
    expect(byId.b2.lanes).toEqual([true]);
    expect(byId.b2.fork).toBe(true);
    expect(byId.b2.last).toBe(false);
    expect(byId.b1.lanes).toEqual([true]);
    expect(byId.b1.fork).toBe(true);
    expect(byId.b1.last).toBe(true);
    expect(byId.a.lanes).toEqual([]);
    expect(byId.a.last).toBe(true);
    expect(byId.a1.lanes).toEqual([false]);

    const deep: any[] = [{ id: "d0", parent: null, kind: "user", label: "d0" }];
    for (let level = 1; level <= 12; level++) {
      const parent = `d${level - 1}`;
      deep.push(
        { id: `d${level}`, parent, kind: "user", label: "main" },
        { id: `s${level}`, parent, kind: "assistant", label: "side" },
      );
    }
    const deepRows = buildTree(deep, { active: "d12" });
    expect(deepRows.find((row) => row.node.id === "d12")!.lanes).toHaveLength(
      MAX_LANES,
    );
    expect(deepRows.every((row) => row.lanes.length <= MAX_LANES)).toBe(true);
  });

  it("ignores missing, later or self parents and does not mutate input", () => {
    const nodes = [
      { id: "root", parent: "missing", kind: "user", label: "root" },
      { id: "self", parent: "self", kind: "assistant", label: "self" },
      { id: "child", parent: "root", kind: "tool", label: "child" },
    ];
    const snapshot = JSON.parse(JSON.stringify(nodes));
    const rows = buildTree(nodes, { active: "child" });
    expect(ids(rows)).toEqual(["root", "child", "self"]);
    expect(rows.map((row) => row.parent)).toEqual([null, 0, null]);
    expect(nodes).toEqual(snapshot);
    expect(buildTree([], { active: "x" })).toEqual([]);
  });
});

describe("helpers", () => {
  it("builds stable node keys and normalized kinds", () => {
    expect(nodeKey({ id: 7 }, 3)).toBe("7");
    expect(nodeKey({}, 3)).toBe("#3");
    expect(nodeKind({ kind: "  Assistant " })).toBe("assistant");
    expect(nodeKind({})).toBe("");
  });

  it("tokenizes search terms", () => {
    expect(searchTerms("  Foo   BAR ")).toEqual(["foo", "bar"]);
    expect(searchTerms(" \n\t ")).toEqual([]);
    expect(searchTerms(null)).toEqual([]);
  });

  it("normalizes whitespace and control line endings", () => {
    expect(normalizeText(" a \r\n b\t c ")).toBe("a b c");
    expect(normalizeText(null)).toBe("");
  });

  it("renders thinking nodes read-only and non-jumpable", () => {
    const thinking = {
      id: "t1:r2",
      parent: "t1",
      kind: "thinking",
      label: "Check the **failure** before retrying",
    };
    expect(nodeKind(thinking)).toBe("thinking");
    expect(summarizeNode(thinking)).toBe("Check the failure before retrying");
    expect(isJumpableNode(thinking)).toBe(false);
    expect(isJumpableNode({ id: "t1", kind: "tool", label: "read" })).toBe(
      true,
    );
    expect(isJumpableNode({ id: null, kind: "tool" })).toBe(false);

    const rows = buildTree(
      [
        { id: "t1", parent: null, kind: "user", label: "ask" },
        thinking,
        { id: "t2", parent: "t1", kind: "assistant", label: "answer" },
      ],
      { active: "t2" },
    );
    expect(rows.map((row) => row.node.id)).toEqual(["t1", "t1:r2", "t2"]);
    expect(rows.map((row) => row.fork)).toEqual([false, false, false]);
  });

  it("summarizes assistant labels into readable single lines", () => {
    expect(
      summarizeNode({
        kind: "assistant",
        label:
          "## Plan\n\n- **first** item\n- see [docs](https://x)\n```ts\ncode\n```",
      }),
    ).toBe("Plan first item see docs");
    expect(
      summarizeNode({
        kind: "assistant",
        label: "Run `cmd` with *care* and ![preview](img.png) now",
      }),
    ).toBe("Run cmd with care and preview now");
    expect(
      summarizeNode({
        kind: "assistant",
        label: "Edit foo_bar_baz.rs and src/my_module.py",
      }),
    ).toBe("Edit foo_bar_baz.rs and src/my_module.py");
    expect(
      summarizeNode({
        kind: "assistant",
        label: "line one\r\nline two",
      }),
    ).toBe("line one line two");
    expect(summarizeNode({ kind: "assistant", label: "" })).toBe("");
    expect(
      summarizeNode({ kind: "user", label: "  plain\r\n  user  text " }),
    ).toBe("plain user text");
  });
});
