import assert from 'node:assert/strict'
import { describe, it } from 'node:test'
import { FakeFigma } from './fake-figma.mjs'

const PNG = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3]).toString('base64')

describe('plugin: create', () => {
  it('builds a nested tree in one undo step and reports depth', async () => {
    const figma = new FakeFigma()
    const r = await figma.call('create', {
      nodes: [{ type: 'FRAME', props: { name: 'Card' }, children: [{ type: 'TEXT', props: { text: 'Hi' } }, { type: 'RECTANGLE' }] }],
    })
    assert.deepEqual(r.changed.map((c) => [c.type, c.depth]), [['FRAME', 0], ['TEXT', 1], ['RECTANGLE', 1]])
    assert.equal(figma.node(r.changed[0].id).children.length, 2)
    assert.equal(figma.undoSteps, 1)
  })

  it('removes a node whose props fail and keeps building its siblings', async () => {
    const figma = new FakeFigma()
    const r = await figma.call('create', { nodes: [{ type: 'FRAME', props: { name: 'Bad', bogus: 1 } }, { type: 'FRAME', props: { name: 'Ok' } }] })
    assert.deepEqual(r.errors, ['FRAME "Bad": unknown property "bogus"'])
    assert.deepEqual(figma.page.children.map((c) => c.name), ['Ok'])
  })

  it('keeps an explicit size fixed and hugs the unsized axis when auto layout is on', async () => {
    const figma = new FakeFigma()
    const r = await figma.call('create', { nodes: [{ type: 'FRAME', props: { layoutMode: 'VERTICAL', width: 1440 } }] })
    const n = figma.node(r.changed[0].id)
    assert.deepEqual([n.width, n.layoutSizingHorizontal, n.layoutSizingVertical], [1440, 'FIXED', 'HUG'])
  })

  it('leaves sizing alone on nodes without auto layout', async () => {
    const figma = new FakeFigma()
    const r = await figma.call('create', { nodes: [{ type: 'FRAME' }] })
    const n = figma.node(r.changed[0].id)
    assert.deepEqual([n.layoutSizingHorizontal, n.layoutSizingVertical], ['FIXED', 'FIXED'])
  })

  it('combines COMPONENT children into a variant set listed before them', async () => {
    const figma = new FakeFigma()
    const r = await figma.call('create', {
      nodes: [{ type: 'COMPONENT_SET', props: { name: 'Pill' }, children: [{ type: 'COMPONENT', props: { name: 'State=Go' } }, { type: 'COMPONENT', props: { name: 'State=Hold' } }] }],
    })
    assert.deepEqual(r.changed.map((c) => `${c.depth} ${c.type} ${c.name}`), ['0 COMPONENT_SET Pill', '1 COMPONENT State=Go', '1 COMPONENT State=Hold'])
    assert.deepEqual(figma.node(r.changed[0].id).children.map((c) => c.name), ['State=Go', 'State=Hold'])
  })

  it('refuses variants that are not components', async () => {
    const figma = new FakeFigma()
    const r = await figma.call('create', { nodes: [{ type: 'COMPONENT_SET', children: [{ type: 'FRAME' }] }] })
    assert.deepEqual(r.errors, ['COMPONENT_SET: children must be COMPONENT, got FRAME', 'COMPONENT_SET: no variants were created'])
    assert.equal(figma.page.children.length, 0)
  })
})

describe('plugin: props', () => {
  it('turns a frame into a component and reports the new id', async () => {
    const figma = new FakeFigma()
    const made = await figma.call('create', { nodes: [{ type: 'FRAME', props: { name: 'Button' }, children: [{ type: 'TEXT', props: { text: 'Go' } }] }] })
    const frameId = made.changed[0].id
    const r = await figma.call('props', { edits: [{ id: frameId, props: { component: true } }] })
    const component = figma.node(r.changed[0].id)
    assert.deepEqual([component.type, component.name, component.children.length], ['COMPONENT', 'Button', 1])
    assert.equal(figma.node(frameId).removed, true)
  })

  it('styles every occurrence of a word, or only the first', async () => {
    const figma = new FakeFigma()
    const made = await figma.call('create', { nodes: [{ type: 'TEXT', props: { text: 'GO go GO' } }] })
    const id = made.changed[0].id
    await figma.call('props', {
      edits: [{ id, props: { textRanges: [{ text: 'GO', fontName: { family: 'Inter', style: 'Bold' } }, { text: 'GO', first: true, fills: '#FF0000' }] } }],
    })
    const ranges = figma.node(id).ranges.map(([m, s, e]) => `${m} ${s}-${e}`)
    assert.deepEqual(ranges, ['FontName 0-2', 'FontName 6-8', 'Fills 0-2'])
  })

  it('applies ranges to the new text when both change in one edit', async () => {
    const figma = new FakeFigma()
    const made = await figma.call('create', { nodes: [{ type: 'TEXT', props: { text: 'old' } }] })
    const id = made.changed[0].id
    await figma.call('props', { edits: [{ id, props: { textRanges: [{ text: 'new', fontSize: 20 }], text: 'brand new' } }] })
    assert.deepEqual(figma.node(id).ranges, [['FontSize', 6, 9, 20]])
  })

  it('reports a range that is not in the text', async () => {
    const figma = new FakeFigma()
    const made = await figma.call('create', { nodes: [{ type: 'TEXT', props: { text: 'abc' } }] })
    const r = await figma.call('props', { edits: [{ id: made.changed[0].id, props: { textRanges: [{ text: 'zz', fontSize: 9 }] } }] })
    assert.deepEqual(r.errors, [`${made.changed[0].id}: "zz" not found in the text`])
  })

  it('fills a node with an image sent as base64', async () => {
    const figma = new FakeFigma()
    const made = await figma.call('create', { nodes: [{ type: 'RECTANGLE' }] })
    const id = made.changed[0].id
    await figma.call('props', { edits: [{ id, props: { image: { data: PNG, scaleMode: 'FIT' } } }] })
    assert.deepEqual(structuredClone(figma.node(id).fills), [{ type: 'IMAGE', imageHash: 'img-11', scaleMode: 'FIT' }])
  })

  it('expands effect shorthand', async () => {
    const figma = new FakeFigma()
    const made = await figma.call('create', { nodes: [{ type: 'FRAME', props: { effects: [{ type: 'glow', color: '#73FB9F80', radius: 20 }, { type: 'blur' }] } }] })
    const effects = structuredClone(figma.node(made.changed[0].id).effects)
    assert.equal(effects.length, 2)
    const [glow, blur] = effects
    assert.deepEqual([glow.type, glow.offset, glow.radius, glow.color.a], ['DROP_SHADOW', { x: 0, y: 0 }, 20, 128 / 255])
    assert.deepEqual([blur.type, blur.radius], ['LAYER_BLUR', 8])
  })

  it('selects and shows the nodes marked select, once per call', async () => {
    const figma = new FakeFigma()
    const r = await figma.call('create', { nodes: [{ type: 'FRAME', props: { select: true } }, { type: 'FRAME' }, { type: 'FRAME', props: { select: true } }] })
    const ids = [r.changed[0].id, r.changed[2].id]
    assert.deepEqual(figma.zoomedTo, ids)
    assert.deepEqual(Array.from(figma.page.selection, (n) => n.id), ids)
  })
})

describe('plugin: calls that overlap, fail or reach other pages', () => {
  it('runs one request at a time: each call is one undo step and shows only its own nodes', async () => {
    const figma = new FakeFigma()
    const a = figma.create('TEXT')
    const b = figma.create('TEXT')
    figma.page.appendChild(a)
    figma.page.appendChild(b)
    await Promise.all([
      figma.call('props', { edits: [{ id: a.id, props: { text: 'A', select: true } }] }),
      figma.call('props', { edits: [{ id: b.id, props: { text: 'B', select: true } }] }),
    ])
    assert.equal(figma.undoSteps, 2)
    assert.deepEqual(figma.zooms, [[a.id], [b.id]])
  })

  it('ends an undo step even when the code of exec_run throws after changing something', async () => {
    const figma = new FakeFigma()
    await assert.rejects(figma.call('exec', { code: 'figma.createFrame(); throw new Error("late")' }), /late/)
    assert.equal(figma.undoSteps, 1)
  })

  it('changes a node on another page without failing on the selection', async () => {
    const figma = new FakeFigma()
    const n = figma.create('FRAME')
    figma.otherPage.appendChild(n)
    const r = await figma.call('props', { edits: [{ id: n.id, props: { name: 'Far', select: true } }] })
    assert.deepEqual(r.errors, [])
    assert.equal(r.changed.length, 1)
    assert.equal(n.name, 'Far')
    assert.equal(figma.otherPage.loaded, true)
    assert.equal(figma.undoSteps, 1)
  })

  it('moves a node to its new parent before it positions it, whatever the key order', async () => {
    const figma = new FakeFigma()
    const target = figma.create('FRAME')
    const n = figma.create('RECTANGLE')
    figma.page.appendChild(target)
    figma.page.appendChild(n)
    const seen = []
    Object.defineProperty(n, 'x', { set: () => seen.push(n.parent.id) })
    await figma.call('props', { edits: [{ id: n.id, props: { x: 5, parent: target.id } }] })
    assert.deepEqual(seen, [target.id])
  })
})

describe('plugin: info and variables', () => {
  it('lists the selection, capped at 50, with the exact count', async () => {
    const figma = new FakeFigma()
    figma.page.selection = Array.from({ length: 60 }, () => {
      const frame = figma.create('FRAME')
      figma.page.appendChild(frame)
      return frame
    })
    const info = await figma.call('info')
    assert.deepEqual([info.selection, info.selected.length, info.protocol], [60, 50, 4])
  })

  it('reads variables per mode, with hex colors and aliases by name', async () => {
    const figma = new FakeFigma()
    figma.variables = {
      collections: [{ id: 'c1', name: 'Theme', modes: [{ modeId: 'm1', name: 'Light' }, { modeId: 'm2', name: 'Dark' }] }],
      variables: [
        { id: 'v1', name: 'brand', resolvedType: 'COLOR', variableCollectionId: 'c1', valuesByMode: { m1: { r: 1, g: 0, b: 0, a: 1 }, m2: { r: 0, g: 0, b: 0, a: 0.5 } } },
        { id: 'v2', name: 'button/bg', resolvedType: 'COLOR', variableCollectionId: 'c1', valuesByMode: { m1: { type: 'VARIABLE_ALIAS', id: 'v1' }, m2: { type: 'VARIABLE_ALIAS', id: 'v1' } } },
        { id: 'v3', name: 'radius', resolvedType: 'FLOAT', variableCollectionId: 'c1', valuesByMode: { m1: 8, m2: 8 } },
      ],
    }
    assert.deepEqual(await figma.call('variables'), [
      {
        name: 'Theme',
        modes: ['Light', 'Dark'],
        variables: [
          { name: 'brand', type: 'COLOR', values: ['#FF0000', '#00000080'] },
          { name: 'button/bg', type: 'COLOR', values: ['→ brand', '→ brand'] },
          { name: 'radius', type: 'FLOAT', values: ['8', '8'] },
        ],
      },
    ])
  })
})

/** A page holding Section > Frame > Text, plus a loose rectangle, with sizes and one auto layout. */
function sampleDocument(figma) {
  figma.loadedFonts.add('Inter/Regular')
  const make = (type, id, name, parent, extra = {}) => {
    const n = figma.create(type)
    figma.nodes.delete(n.id)
    n.id = id
    figma.nodes.set(id, n)
    n.name = name
    Object.assign(n, extra)
    parent.appendChild(n)
    return n
  }
  const section = make('SECTION', '1:1', 'Review', figma.page, { absoluteBoundingBox: { x: 0, y: 0, width: 2000, height: 1400 } })
  const frame = make('FRAME', '2:1', 'Home', section, {
    absoluteBoundingBox: { x: 10, y: 20, width: 800, height: 600 },
    layoutMode: 'VERTICAL',
    itemSpacing: 12,
    paddingLeft: 8,
    paddingRight: 8,
    paddingTop: 8,
    paddingBottom: 8,
    primaryAxisAlignItems: 'MIN',
    counterAxisAlignItems: 'CENTER',
    layoutSizingHorizontal: 'FILL',
    fills: [{ type: 'SOLID', color: { r: 1, g: 1, b: 1 }, opacity: 1 }],
    cornerRadius: 8,
  })
  const title = make('TEXT', '3:1', 'Title', frame, {
    characters: 'Società',
    absoluteBoundingBox: { x: 20, y: 30, width: 100, height: 20 },
    fontSize: 16,
    fontWeight: 700,
    lineHeight: { unit: 'PERCENT', value: 150 },
    fills: [{ type: 'SOLID', color: { r: 0, g: 0, b: 0 }, opacity: 0.5 }],
  })
  const hidden = make('TEXT', '3:2', 'Hidden', frame, { characters: 'secret', visible: false, absoluteBoundingBox: { x: 0, y: 0, width: 1, height: 1 } })
  const loose = make('RECTANGLE', '4:1', 'Divider', figma.page, { absoluteBoundingBox: { x: 5, y: 5, width: 10, height: 10 } })
  return { section, frame, title, hidden, loose }
}

describe('plugin: read (live reads as REST file JSON)', () => {
  it('lists the pages without loading any', async () => {
    const figma = new FakeFigma()
    sampleDocument(figma)
    const r = await figma.call('read', { detail: 'pages' })
    assert.equal(r.name, 'Test file')
    assert.deepEqual(r.document.children, [
      { id: '0:1', name: 'Page 1', type: 'CANVAS' },
      { id: '0:2', name: 'Page 2', type: 'CANVAS' },
    ])
    assert.deepEqual([figma.page.loads, figma.otherPage.loads], [0, 0])
  })

  it('reads only the page of the nodes asked for, with the parents above them', async () => {
    const figma = new FakeFigma()
    sampleDocument(figma)
    const r = await figma.call('read', { ids: ['3:1'], detail: 'text' })
    assert.deepEqual([figma.page.loads, figma.otherPage.loads], [1, 0])
    const [page] = r.document.children
    assert.deepEqual([page.id, page.type], ['0:1', 'CANVAS'])
    const [section] = page.children
    assert.deepEqual([section.id, section.type, section.name], ['1:1', 'SECTION', 'Review'])
    assert.deepEqual(section.children.map((c) => c.id), ['2:1'])
    const [text] = section.children[0].children
    assert.deepEqual(text, { id: '3:1', name: 'Title', type: 'TEXT', characters: 'Società', absoluteBoundingBox: { x: 20, y: 30, width: 100, height: 20 } })
  })

  it('reads a node once when another asked-for node contains it', async () => {
    const figma = new FakeFigma()
    sampleDocument(figma)
    const r = await figma.call('read', { ids: ['3:1', '2:1', '3:1'], detail: 'text' })
    const frame = r.document.children[0].children[0].children[0]
    assert.equal(frame.id, '2:1')
    assert.deepEqual(frame.children.map((c) => c.id), ['3:1', '3:2'])
    assert.equal(JSON.stringify(r).split('"3:1"').length, 2)
  })

  it('skips ids that no node has', async () => {
    const figma = new FakeFigma()
    sampleDocument(figma)
    const r = await figma.call('read', { ids: ['9:99'], detail: 'text' })
    assert.deepEqual(r.document.children, [])
  })

  it('outlines screens without their contents and keeps hidden flags', async () => {
    const figma = new FakeFigma()
    const { hidden } = sampleDocument(figma)
    hidden.parent.visible = false
    const r = await figma.call('read', { ids: ['0:1'], detail: 'outline' })
    const [page] = r.document.children
    assert.deepEqual(page.children.map((c) => c.type), ['SECTION', 'RECTANGLE'])
    const [frame] = page.children[0].children
    assert.deepEqual([frame.id, frame.visible, frame.children], ['2:1', false, undefined])
    assert.equal(frame.fills, undefined)
    assert.equal(frame.characters, undefined)
    assert.deepEqual(frame.absoluteBoundingBox, { x: 10, y: 20, width: 800, height: 600 })
  })

  it('writes what the structure view reads, leaving out Figma\'s defaults', async () => {
    const figma = new FakeFigma()
    const { frame } = sampleDocument(figma)
    figma.styles.set('S:abc,', { key: 'abc', name: 'Brand/Ink', type: 'PAINT', description: 'Body ink' })
    figma.node('3:1').fillStyleId = 'S:abc,'
    figma.node('3:1').fillStyleId = 'S:abc,'
    const r = await figma.call('read', { ids: ['2:1'], detail: 'full' })
    const out = r.document.children[0].children[0].children[0]
    assert.deepEqual(
      { ...out, children: undefined },
      {
        id: '2:1',
        name: 'Home',
        type: 'FRAME',
        absoluteBoundingBox: { x: 10, y: 20, width: 800, height: 600 },
        fills: [{ type: 'SOLID', color: { r: 1, g: 1, b: 1, a: 1 } }],
        cornerRadius: 8,
        layoutMode: 'VERTICAL',
        itemSpacing: 12,
        paddingLeft: 8,
        paddingRight: 8,
        paddingTop: 8,
        paddingBottom: 8,
        counterAxisAlignItems: 'CENTER',
        layoutSizingHorizontal: 'FILL',
        children: undefined,
      },
    )
    const [title, hidden] = out.children
    assert.deepEqual(title.style, { fontFamily: 'Inter', fontWeight: 700, fontSize: 16, lineHeightPx: 24 })
    assert.deepEqual(title.fills, [{ type: 'SOLID', opacity: 0.5, color: { r: 0, g: 0, b: 0, a: 1 } }])
    assert.deepEqual(title.styles, { fill: 'S:abc,' })
    assert.equal(hidden.visible, false)
    assert.deepEqual(r.styles, { 'S:abc,': { key: 'abc', name: 'Brand/Ink', styleType: 'FILL', description: 'Body ink' } })
    assert.equal(frame.children.length, 2)
  })

  it('names the main component of an instance and its set', async () => {
    const figma = new FakeFigma()
    const { frame } = sampleDocument(figma)
    const set = figma.create('COMPONENT_SET')
    set.name = 'Button'
    const main = figma.create('COMPONENT')
    main.name = 'State=Default'
    set.appendChild(main)
    const instance = figma.create('INSTANCE')
    instance.mainComponent = main
    frame.appendChild(instance)
    const r = await figma.call('read', { ids: ['2:1'], detail: 'full' })
    const inst = r.document.children[0].children[0].children[0].children.at(-1)
    assert.equal(inst.componentId, main.id)
    assert.deepEqual(r.components[main.id], { key: undefined, name: 'State=Default', componentSetId: set.id })
    assert.equal(r.componentSets[set.id].name, 'Button')
  })

  it('stops at the depth asked for, one level below the node it names', async () => {
    const figma = new FakeFigma()
    sampleDocument(figma)
    const r = await figma.call('read', { ids: ['1:1'], detail: 'full', depth: 1 })
    const section = r.document.children[0].children[0]
    assert.deepEqual(section.children.map((c) => [c.id, c.children]), [['2:1', undefined]])
  })

  it('reads every page, loading each, when no ids are given', async () => {
    const figma = new FakeFigma()
    sampleDocument(figma)
    const r = await figma.call('read', { detail: 'text' })
    assert.deepEqual(r.document.children.map((p) => p.id), ['0:1', '0:2'])
    assert.deepEqual([figma.page.loads, figma.otherPage.loads], [1, 1])
  })
})
