import type { SnapshotNaming } from "./naming.ts"

// Some dialogs have no ARIA modal state. Look for an actual overlay above the page before narrowing the snapshot.
export const findCustomModalInBrowser = ({ isVisible, styleOf }: SnapshotNaming): { element: Element; kind: string } | undefined => {
  const topmostOf = (candidates: Element[]): Element => {
    const hit = candidates.filter((candidate) => {
      const rect = candidate.getBoundingClientRect()
      const top = document.elementFromPoint?.(rect.left + rect.width / 2, rect.top + rect.height / 2)
      return top !== null && top !== undefined && candidate.contains(top)
    })
    return (hit.length > 0 ? hit : candidates).at(-1)!
  }
  const uiDialogs = Array.from(document.querySelectorAll(".ui-dialog")).filter(isVisible)
  if (uiDialogs.length > 0 && Array.from(document.querySelectorAll(".ui-widget-overlay")).some(isVisible)) {
    return { element: topmostOf(uiDialogs), kind: "jQuery UI dialog" }
  }
  const width = window.innerWidth
  const height = window.innerHeight
  if (typeof document.elementsFromPoint !== "function" || width < 100 || height < 100) return
  const page: Element[] = [document.documentElement, document.body]
  const fullViewport = (element: Element): boolean => {
    const position = styleOf(element).position
    if (position !== "fixed" && position !== "absolute") return false
    const rect = element.getBoundingClientRect()
    return rect.left <= 2 && rect.top <= 2 && rect.right >= width - 2 && rect.bottom >= height - 2
  }
  const alpha = (color: string): number => {
    if (color === "transparent") return 0
    const parts = /rgba?\(([^)]*)\)/.exec(color)?.[1]?.split(/[,\s/]+/).filter(Boolean) ?? []
    return parts.length >= 4 ? Number.parseFloat(parts[3]!) : 1
  }
  const dims = (element: Element): boolean => {
    const style = styleOf(element)
    if (style.pointerEvents === "none" || Number.parseInt(style.zIndex, 10) < 0) return false
    const background = alpha(style.backgroundColor)
    const opacity = Number.parseFloat(style.opacity)
    return (style.backdropFilter ?? "none") !== "none" || (background > 0 && background * opacity < 1)
  }
  const cornerStacks = [[4, 4], [width - 5, 4], [4, height - 5], [width - 5, height - 5]]
    .map(([x, y]) => document.elementsFromPoint(x!, y!))
  const overlay = cornerStacks[0]!.find((element) => !page.includes(element) && fullViewport(element) && dims(element))
  if (!overlay) return
  const onTopAt = (stack: Element[]): boolean => {
    const index = stack.indexOf(overlay)
    return index !== -1 && stack.slice(0, index).every((element) => fullViewport(element) && !element.contains(overlay))
  }
  if (!cornerStacks.every(onTopAt)) return

  const layers = new Set(cornerStacks.flatMap((stack) => stack.slice(0, stack.indexOf(overlay) + 1)))
  const points: [number, number][] = []
  const around = [
    ...[...layers].flatMap((layer) => Array.from(layer.children)),
    ...[overlay.previousElementSibling, overlay.nextElementSibling, overlay.nextElementSibling?.nextElementSibling]
      .filter((element): element is Element => element !== null && element !== undefined),
  ]
  for (const element of around.slice(0, 24)) {
    const rect = element.getBoundingClientRect()
    if (rect.width >= 1 && rect.height >= 1) points.push([rect.left + rect.width / 2, rect.top + rect.height / 2])
  }
  for (let row = 1; row <= 5; row++) {
    for (let column = 1; column <= 5; column++) points.push([width * column / 6, height * row / 6])
  }
  let above: Element | undefined
  let pageUnder = false
  for (const [x, y] of points) {
    if (x < 0 || y < 0 || x >= width || y >= height) continue
    const stack = document.elementsFromPoint(x, y)
    const index = stack.indexOf(overlay)
    if (index === -1) continue
    if (stack.slice(index + 1).some((element) => !element.contains(overlay))) pageUnder = true
    const top = stack[0]
    if (!above && top && !layers.has(top) && index > 0) above = top
  }
  if (!above || !pageUnder) return
  const branchUnder = (ancestor: Element): Element | undefined => {
    let node: Element | null | undefined = above
    while (node && node.parentElement !== ancestor) node = node.parentElement
    return node ?? undefined
  }
  let common: Element | null = overlay.contains(above) ? overlay : overlay.parentElement
  while (common && !common.contains(above)) common = common.parentElement
  let dialog = common ? branchUnder(common) : undefined
  while (dialog && fullViewport(dialog) && dialog !== above) {
    const inner = branchUnder(dialog)
    if (!inner) break
    dialog = inner
  }
  if (!dialog || page.includes(dialog) || !isVisible(dialog)) return
  const marked = above.closest?.("dialog, [role='dialog'], [role='alertdialog']")
  return { element: marked && dialog.contains(marked) ? marked : dialog, kind: "over a full-page overlay" }
}
