import { describe, expect, it } from 'vitest'
import type { IBufferRange, Terminal } from '@xterm/xterm'
import { clipScrolledOutSelection } from './terminalSelection'

function setup(position: IBufferRange | undefined, viewportY = 0) {
  const container = document.createElement('div')
  const overlay = document.createElement('div')
  overlay.className = 'xterm-selection'
  container.appendChild(overlay)

  const term = {
    getSelectionPosition: () => position,
    buffer: { active: { viewportY } },
    rows: 24,
  } as unknown as Terminal

  return { container, overlay, term }
}

function addSelectionRect(overlay: HTMLElement) {
  const rect = document.createElement('div')
  overlay.appendChild(rect)
  return rect
}

describe('clipScrolledOutSelection', () => {
  it('removes the overlay when the selection scrolled above the viewport', async () => {
    const { container, overlay, term } = setup({ start: { x: 0, y: 1 }, end: { x: 80, y: 5 } }, 20)
    clipScrolledOutSelection(term, container)
    addSelectionRect(overlay)

    await Promise.resolve()

    expect(overlay.childElementCount).toBe(0)
  })

  it('removes the overlay when the selection scrolled below the viewport', async () => {
    const { container, overlay, term } = setup({ start: { x: 0, y: 45 }, end: { x: 80, y: 50 } }, 20)
    clipScrolledOutSelection(term, container)
    addSelectionRect(overlay)

    await Promise.resolve()

    expect(overlay.childElementCount).toBe(0)
  })

  it('keeps the overlay while any part of the selection is visible', async () => {
    const { container, overlay, term } = setup({ start: { x: 0, y: 10 }, end: { x: 80, y: 12 } }, 5)
    clipScrolledOutSelection(term, container)
    const rect = addSelectionRect(overlay)

    await Promise.resolve()

    expect(overlay.children).toContain(rect)
  })

  it('keeps the overlay while the selection ends on the first visible row', async () => {
    const { container, overlay, term } = setup({ start: { x: 0, y: 15 }, end: { x: 0, y: 20 } }, 20)
    clipScrolledOutSelection(term, container)
    const rect = addSelectionRect(overlay)

    await Promise.resolve()

    expect(overlay.children).toContain(rect)
  })

  it('ignores draws that arrive with no selection', async () => {
    const { container, overlay, term } = setup(undefined)
    clipScrolledOutSelection(term, container)
    const rect = addSelectionRect(overlay)

    await Promise.resolve()

    expect(overlay.children).toContain(rect)
  })

  it('ignores overlays emptied by xterm itself', async () => {
    const { container, overlay, term } = setup(undefined)
    clipScrolledOutSelection(term, container)
    addSelectionRect(overlay)
    overlay.replaceChildren()

    await Promise.resolve()

    expect(overlay.childElementCount).toBe(0)
  })

  it('does nothing when the renderer has no selection overlay', () => {
    const { term } = setup(undefined)
    const container = document.createElement('div')

    const clipping = clipScrolledOutSelection(term, container)

    expect(() => clipping.dispose()).not.toThrow()
  })

  it('stops observing after dispose', async () => {
    const { container, overlay, term } = setup({ start: { x: 0, y: 1 }, end: { x: 80, y: 5 } }, 20)
    const clipping = clipScrolledOutSelection(term, container)
    clipping.dispose()
    const rect = addSelectionRect(overlay)

    await Promise.resolve()

    expect(overlay.children).toContain(rect)
  })
})
