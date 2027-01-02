const MAX_CHARS = 200_000;
const MAX_NODES = 5_000;
const MAX_DEPTH = 32;

// Pretty printing is optional. Bound both the input and nesting before allocating an
// indented string: a short deeply nested value can otherwise expand to many megabytes.
export function prettyCellJson(raw: string): string | null {
  if (raw.length > MAX_CHARS || !/^[\s]*[\[{]/.test(raw)) return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return null;
  }
  const stack = [{ value: parsed, depth: 0 }];
  let nodes = 0;
  while (stack.length > 0) {
    const { value, depth } = stack.pop()!;
    if (++nodes > MAX_NODES || depth > MAX_DEPTH) return null;
    if (value !== null && typeof value === "object") {
      const children = Object.values(value);
      if (children.length + nodes + stack.length > MAX_NODES) return null;
      for (const child of children) stack.push({ value: child, depth: depth + 1 });
    }
  }
  const pretty = JSON.stringify(parsed, null, 2);
  return pretty.length <= MAX_CHARS ? pretty : null;
}
