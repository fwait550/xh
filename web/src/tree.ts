export const MAX_LANES = 8;

export interface TreeRow {
  node: any;
  /** Index of the node in the original `nodes` array. */
  index: number;
  /** Index of the nearest visible ancestor, or null for a top-level row. */
  parent: number | null;
  hasChildren: boolean;
  folded: boolean;
  /** True for the active node and every one of its visible ancestors. */
  active: boolean;
  /** True only for the active node itself. */
  current: boolean;
  /** Whether this row is a child in a fork and gets an elbow connector. */
  fork: boolean;
  /** Whether this row is the last visible sibling in its fork. */
  last: boolean;
  /** Vertical guide columns inherited from ancestor forks. */
  lanes: readonly boolean[];
  /** Logical tree depth (search lifts matching descendants). */
  level: number;
}

export interface BuildTreeOptions {
  active?: string | null;
  query?: string;
  folded?: ReadonlySet<string>;
}

export function nodeKey(node: any, index: number): string {
  return node?.id != null ? String(node.id) : `#${index}`;
}

export function nodeKind(node: any): string {
  return String(node?.kind ?? "")
    .trim()
    .toLowerCase();
}

/** Thinking rows are read-only summaries and cannot be entered or resumed. */
export function isJumpableNode(node: any): boolean {
  if (node?.id == null) return false;
  return nodeKind(node) !== "thinking";
}

export function searchTerms(query: string | null | undefined): string[] {
  return String(query ?? "")
    .trim()
    .toLowerCase()
    .split(/\s+/)
    .filter(Boolean);
}

export function normalizeText(value: unknown): string {
  return String(value ?? "")
    .replace(/\r\n?/g, "\n")
    .replace(/\s+/g, " ")
    .trim();
}

/**
 * Turn a node label into a compact, readable single-line summary.
 * Assistant messages stop before a fenced code block and common Markdown
 * markers are stripped so the branch label stays legible in a narrow panel.
 * Underscores are left untouched so file names like `foo_bar_baz.rs` survive.
 */
export function summarizeNode(node: any): string {
  let text = String(node?.label ?? "");
  if (nodeKind(node) === "assistant") {
    const fence = text.indexOf("```");
    if (fence >= 0) text = text.slice(0, fence);
  }
  text = text
    .replace(/\r\n?/g, "\n")
    .replace(/```[\s\S]*$/g, "")
    .replace(/!\[([^\]]*)\]\([^)]*\)/g, "$1")
    .replace(/\[([^\]]+)\]\([^)]*\)/g, "$1")
    .replace(
      /^[ \t]{0,3}(?:#{1,6}[ \t]+|>[ \t]?|[-*+][ \t]+|\d+[.)][ \t]+)/gm,
      "",
    )
    .replace(/`([^`]*)`/g, "$1")
    .replace(/\*\*\*([^*]+)\*\*\*/g, "$1")
    .replace(/\*\*([^*]+)\*\*/g, "$1")
    .replace(/\*([^*\s][^*]*?)\*/g, "$1")
    .replace(/~~([^~]+)~~/g, "$1")
    .replace(/\s+/g, " ")
    .trim();
  return text;
}

function capLanes(lanes: boolean[]): boolean[] {
  return lanes.length > MAX_LANES
    ? lanes.slice(lanes.length - MAX_LANES)
    : lanes;
}

interface GroupTask {
  group: number[];
  parent: number | null;
  lanes: readonly boolean[];
  level: number;
}

interface RowTask {
  index: number;
  parent: number | null;
  lanes: readonly boolean[];
  level: number;
  fork: boolean;
  last: boolean;
}

/**
 * Flatten the conversation graph into visible rows, mirroring the TUI tree:
 * - active branches are rotated to the front of each sibling group;
 * - only forks add indentation/connectors, so single chains stay aligned;
 * - folded rows hide their descendants;
 * - search keeps matching nodes and lifts them under their nearest matching
 *   ancestor.
 *
 * Both the search pass and the row flattening use explicit stacks so long
 * histories (tens of thousands of nodes) never overflow the call stack.
 */
export function buildTree(
  nodes: readonly any[],
  options: BuildTreeOptions = {},
): TreeRow[] {
  const list = Array.isArray(nodes) ? nodes : [];
  const count = list.length;
  if (!count) return [];

  const idMap = new Map<string, number>();
  for (let i = 0; i < count; i++) {
    const node = list[i];
    if (node?.id != null) idMap.set(String(node.id), i);
  }

  const parents: (number | null)[] = new Array(count).fill(null);
  const children: number[][] = Array.from({ length: count }, () => []);
  for (let i = 0; i < count; i++) {
    const rawParent = list[i]?.parent;
    const parent = rawParent != null ? idMap.get(String(rawParent)) : undefined;
    if (parent !== undefined && parent < i) {
      parents[i] = parent;
      children[parent].push(i);
    }
  }

  const activeId = options.active != null ? String(options.active) : null;
  let activeIndex = -1;
  if (activeId !== null) {
    const found = list.findIndex(
      (node) => node?.id != null && String(node.id) === activeId,
    );
    if (found >= 0) activeIndex = found;
  }
  const activeSet = new Set<number>();
  for (let i = activeIndex; i >= 0; i = parents[i] ?? -1) {
    if (activeSet.has(i)) break;
    activeSet.add(i);
  }

  const terms = searchTerms(options.query);
  const filtering = terms.length > 0;
  const foldedSet = options.folded ?? new Set<string>();

  let visibleChildren: number[][];
  let visibleRoots: number[];
  if (!filtering) {
    visibleChildren = children;
    visibleRoots = [];
    for (let i = 0; i < count; i++) {
      if (parents[i] === null) visibleRoots.push(i);
    }
  } else {
    visibleChildren = Array.from({ length: count }, () => []);
    visibleRoots = [];
    const stack: { index: number; attach: number[] | null }[] = [];
    for (let i = count - 1; i >= 0; i--) {
      if (parents[i] === null) stack.push({ index: i, attach: null });
    }
    while (stack.length) {
      const { index, attach } = stack.pop()!;
      const node = list[index];
      const haystack =
        `${String(node?.kind ?? "")} ${String(node?.label ?? "")}`.toLowerCase();
      const matched = terms.every((term) => haystack.includes(term));
      let target = attach;
      if (matched) {
        if (attach === null) visibleRoots.push(index);
        else attach.push(index);
        target = visibleChildren[index];
      }
      const next = children[index];
      for (let k = next.length - 1; k >= 0; k--) {
        stack.push({ index: next[k], attach: target });
      }
    }
  }

  const ordered = (group: number[]): number[] => {
    if (group.length < 2) return group;
    let pos = 0;
    for (; pos < group.length; pos++) {
      if (activeSet.has(group[pos])) break;
    }
    if (pos <= 0 || pos >= group.length) return group;
    return [group[pos], ...group.slice(0, pos), ...group.slice(pos + 1)];
  };

  const rows: TreeRow[] = [];
  const stack: (GroupTask | RowTask)[] = [
    { group: visibleRoots, parent: null, lanes: [], level: 1 },
  ];
  while (stack.length) {
    const task = stack.pop()!;
    if ("group" in task) {
      const thoughts = task.group.filter(
        (i) => nodeKind(list[i]) === "thinking",
      );
      const branches = ordered(
        task.group.filter((i) => nodeKind(list[i]) !== "thinking"),
      );
      const siblings = [...thoughts, ...branches];
      for (let pos = siblings.length - 1; pos >= 0; pos--) {
        stack.push({
          index: siblings[pos],
          parent: task.parent,
          lanes: task.lanes,
          level: task.level,
          fork: pos >= thoughts.length && branches.length > 1,
          last: pos === siblings.length - 1,
        });
      }
      continue;
    }

    const index = task.index;
    const node = list[index];
    const visible = visibleChildren[index];
    const hasChildren = visible.length > 0;
    const folded = hasChildren && foldedSet.has(nodeKey(node, index));
    rows.push({
      node,
      index,
      parent: task.parent,
      hasChildren,
      folded,
      active: activeSet.has(index),
      current: index === activeIndex,
      fork: task.fork,
      last: task.last,
      lanes: task.lanes,
      level: task.level,
    });
    if (!hasChildren || folded) continue;
    const nextLanes = task.fork
      ? capLanes([...task.lanes, !task.last])
      : task.lanes;
    stack.push({
      group: visible,
      parent: index,
      lanes: nextLanes,
      level: task.level + 1,
    });
  }

  return rows;
}
