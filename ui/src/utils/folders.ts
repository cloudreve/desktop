export const join = (path: string, name: string) => (path ? `${path}/${name}` : name);

const isBelow = (path: string, folder: string) => path.startsWith(`${folder}/`);

// `excluded` holds the topmost folders that are not synced
export function folderState(excluded: string[], path: string): "synced" | "partly" | "excluded" {
  if (excluded.some((folder) => folder === path || isBelow(path, folder))) return "excluded";
  return excluded.some((folder) => isBelow(folder, path)) ? "partly" : "synced";
}

// `children` lists the names in every folder above `path`
export function toggleFolder(excluded: string[], children: Record<string, string[]>, path: string): string[] {
  const others = excluded.filter((folder) => folder !== path && !isBelow(folder, path));
  if (folderState(excluded, path) === "synced") return [...others, path];
  const above = excluded.find((folder) => isBelow(path, folder));
  if (!above) return others;
  // Only this folder is synced again, so what is next to it has to be excluded by itself
  const result = others.filter((folder) => folder !== above);
  let current = above;
  for (const part of path.slice(above.length + 1).split("/")) {
    const next = join(current, part);
    result.push(...(children[current] ?? []).map((name) => join(current, name)).filter((sibling) => sibling !== next));
    current = next;
  }
  return result;
}
