import type { Terminal } from '@xterm/xterm'

/**
 * xterm's DOM renderer clears its selection render model when the selection
 * scrolls out of view, then still paints the cleared model's first row
 * (xtermjs/xterm.js#4933). The overlay therefore keeps a highlight strip pinned
 * to the top of the screen after the selected text is gone. Drop those stale
 * rectangles; the selection itself stays intact, so copy keeps working.
 */
export function clipScrolledOutSelection(
  term: Terminal,
  container: HTMLElement,
): { dispose: () => void } {
  const overlay = container.querySelector<HTMLElement>('.xterm-selection')
  if (!overlay) return { dispose: () => {} }

  const observer = new MutationObserver(() => {
    if (overlay.childElementCount === 0) return
    const position = term.getSelectionPosition()
    if (!position) return
    const viewportStart = term.buffer.active.viewportY
    const viewportEnd = viewportStart + term.rows - 1
    if (position.end.y < viewportStart || position.start.y > viewportEnd) {
      overlay.replaceChildren()
    }
  })
  observer.observe(overlay, { childList: true })
  return { dispose: () => observer.disconnect() }
}
