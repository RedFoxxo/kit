// kit bridge, plugin side: runs requests from kit with the Plugin API.
// The UI iframe holds the WebSocket; this file has no network access.
const VERSION = '1.0.0'
// Bump with PROTOCOL in src/bridge/mod.rs whenever methods or their parameters change.
const PROTOCOL = 4
const DEFAULT_FONT = { family: 'Inter', style: 'Regular' }
/** Selected nodes listed by `info`; the count is always exact. */
const SELECTION_LIMIT = 50

figma.showUI(__html__, { width: 260, height: 110, themeColors: true })

function hexPaint(hex) {
  const m = /^#?([0-9a-f]{6})([0-9a-f]{2})?$/i.exec(String(hex).trim())
  if (!m) throw new Error(`not a color: ${hex}`)
  const n = parseInt(m[1], 16)
  return {
    type: 'SOLID',
    color: { r: ((n >> 16) & 255) / 255, g: ((n >> 8) & 255) / 255, b: (n & 255) / 255 },
    opacity: m[2] ? parseInt(m[2], 16) / 255 : 1,
  }
}

const paints = (value) => (Array.isArray(value) ? value : [value]).map((p) => (typeof p === 'string' ? hexPaint(p) : p))
const summary = (n) => ({ id: n.id, type: n.type, name: n.name })

/** Effects from shorthand ({ type: 'drop' | 'inner' | 'glow' | 'blur' | 'background-blur', color, x, y, radius, spread }) or Figma's own shape. */
function effects(value) {
  return (Array.isArray(value) ? value : [value]).map((e) => {
    if (/^[A-Z_]+$/.test(e.type)) return e
    if (e.type === 'blur' || e.type === 'background-blur') {
      return { type: e.type === 'blur' ? 'LAYER_BLUR' : 'BACKGROUND_BLUR', blurType: 'NORMAL', radius: e.radius ?? 8, visible: true }
    }
    const p = hexPaint(e.color ?? '#00000040')
    const glow = e.type === 'glow'
    return {
      type: e.type === 'inner' ? 'INNER_SHADOW' : 'DROP_SHADOW',
      color: { ...p.color, a: p.opacity },
      offset: { x: glow ? 0 : (e.x ?? 0), y: glow ? 0 : (e.y ?? 4) },
      radius: e.radius ?? (glow ? 16 : 8),
      spread: e.spread ?? 0,
      visible: true,
      blendMode: 'NORMAL',
    }
  })
}

async function nodeById(id) {
  const n = await figma.getNodeByIdAsync(id)
  if (!n) throw new Error(`no node ${id}`)
  // With dynamic-page access a page's content is there only after the page is loaded.
  const page = pageOf(n)
  if (page && page !== figma.currentPage && typeof page.loadAsync === 'function') await page.loadAsync()
  return n
}

/** Fonts used by a text node must be loaded before any text change. */
async function loadFonts(n) {
  if (n.type !== 'TEXT') throw new Error(`${n.id} is ${n.type}, not TEXT`)
  const fonts = n.characters.length > 0 ? n.getRangeAllFontNames(0, n.characters.length) : [n.fontName]
  for (const f of fonts) if (f !== figma.mixed) await figma.loadFontAsync(f)
}

async function localStyle(kind, name) {
  const list =
    kind === 'paint' ? await figma.getLocalPaintStylesAsync() : kind === 'text' ? await figma.getLocalTextStylesAsync() : await figma.getLocalEffectStylesAsync()
  const s = list.find((x) => x.id === name || x.name === name)
  if (!s) throw new Error(`no ${kind} style "${name}"`)
  return s
}

/**
 * Character ranges a `textRanges` item targets: `start`/`end`, or every
 * (or the first, with `first: true`) occurrence of `text`.
 */
function rangesOf(characters, r) {
  if (typeof r.start === 'number') {
    const end = typeof r.end === 'number' ? r.end : characters.length
    if (r.start < 0 || end > characters.length || r.start >= end) throw new Error(`range ${r.start}–${end} outside the text (${characters.length} characters)`)
    return [[r.start, end]]
  }
  if (typeof r.text !== 'string' || r.text === '') throw new Error('a text range needs start/end or text')
  const found = []
  for (let i = characters.indexOf(r.text); i !== -1; i = characters.indexOf(r.text, i + r.text.length)) {
    found.push([i, i + r.text.length])
    if (r.first) break
  }
  if (found.length === 0) throw new Error(`"${r.text}" not found in the text`)
  return found
}

async function applyRanges(n, ranges) {
  await loadFonts(n)
  for (const r of ranges) {
    if (r.fontName) await figma.loadFontAsync(r.fontName)
    for (const [s, e] of rangesOf(n.characters, r)) {
      if (r.fontName) n.setRangeFontName(s, e, r.fontName)
      if (r.fontSize !== undefined) n.setRangeFontSize(s, e, r.fontSize)
      if (r.fills !== undefined) n.setRangeFills(s, e, paints(r.fills))
      if (r.textDecoration) n.setRangeTextDecoration(s, e, r.textDecoration)
      if (r.textCase) n.setRangeTextCase(s, e, r.textCase)
      if (r.letterSpacing !== undefined) n.setRangeLetterSpacing(s, e, r.letterSpacing)
      if (r.hyperlink !== undefined) n.setRangeHyperlink(s, e, r.hyperlink ? { type: 'URL', value: r.hyperlink } : null)
    }
  }
}

const PLAIN = new Set([
  'name', 'visible', 'locked', 'x', 'y', 'rotation', 'opacity', 'blendMode', 'cornerRadius', 'strokeWeight', 'strokeAlign',
  'itemSpacing', 'counterAxisSpacing', 'layoutMode', 'primaryAxisAlignItems', 'counterAxisAlignItems', 'layoutSizingHorizontal',
  'layoutSizingVertical', 'layoutWrap', 'layoutGrow', 'layoutAlign', 'layoutPositioning', 'clipsContent', 'constraints', 'arcData',
])
const TEXT_PLAIN = new Set(['fontSize', 'textAlignHorizontal', 'textAutoResize', 'lineHeight', 'letterSpacing', 'textCase', 'textDecoration'])

/** Nodes to select and bring into view once the current call is done (`select: true`). */
let toSelect = []

/** Applies props; returns the node, which `component: true` replaces with a new component. */
async function apply(n, props) {
  // The new parent and position first, so x and y (set in any key order) are relative to the final parent.
  const rank = (k) => (k === 'parent' ? 0 : k === 'index' ? 1 : 2)
  const entries = Object.entries(props).sort((a, b) => rank(a[0]) - rank(b[0]))
  for (const [k, v] of entries) {
    if (PLAIN.has(k)) n[k] = v
    else if (TEXT_PLAIN.has(k)) {
      await loadFonts(n)
      n[k] = v
    } else if (k === 'text') {
      await loadFonts(n)
      n.characters = String(v)
    } else if (k === 'fontName') {
      await figma.loadFontAsync(v)
      await loadFonts(n)
      n.fontName = v
    } else if (k === 'width') n.resize(v, n.height)
    else if (k === 'height') n.resize(n.width, v)
    else if (k === 'padding') {
      const [t, r, b, l] = Array.isArray(v) ? (v.length === 2 ? [v[0], v[1], v[0], v[1]] : v) : [v, v, v, v]
      Object.assign(n, { paddingTop: t, paddingRight: r, paddingBottom: b, paddingLeft: l })
    } else if (k === 'fills') n.fills = paints(v)
    else if (k === 'effects') n.effects = effects(v)
    else if (k === 'strokes') n.strokes = paints(v)
    else if (k === 'image') {
      // kit has already read the file or URL and sends the bytes as base64.
      const image = figma.createImage(figma.base64Decode(v.data))
      n.fills = [{ type: 'IMAGE', imageHash: image.hash, scaleMode: v.scaleMode || 'FILL' }]
    } else if (k === 'fillStyle') await n.setFillStyleIdAsync((await localStyle('paint', v)).id)
    else if (k === 'strokeStyle') await n.setStrokeStyleIdAsync((await localStyle('paint', v)).id)
    else if (k === 'effectStyle') await n.setEffectStyleIdAsync((await localStyle('effect', v)).id)
    else if (k === 'textStyle') {
      const s = await localStyle('text', v)
      await figma.loadFontAsync(s.fontName)
      await n.setTextStyleIdAsync(s.id)
    } else if (k === 'componentProperties') n.setProperties(v)
    else if (k === 'parent') (await nodeById(String(v))).appendChild(n)
    else if (k === 'index') n.parent.insertChild(v, n)
    else if (k === 'textRanges' || k === 'component' || k === 'select') continue
    else throw new Error(`unknown property "${k}"`)
  }
  // Ranges after the loop, so they apply to the final text whatever the key order.
  if (props.textRanges) await applyRanges(n, props.textRanges)
  // Turning on auto layout makes a frame hug its content, which would undo an
  // explicit width or height. A size given without its own sizing mode stays fixed.
  if ('layoutMode' in n && n.layoutMode !== 'NONE') {
    const w = 'width' in props && !('layoutSizingHorizontal' in props)
    const h = 'height' in props && !('layoutSizingVertical' in props)
    if (w) n.layoutSizingHorizontal = 'FIXED'
    if (h) n.layoutSizingVertical = 'FIXED'
    if (w || h) n.resize(w ? props.width : n.width, h ? props.height : n.height)
  }
  if (props.component) {
    if (n.type === 'COMPONENT') throw new Error(`${n.id} is already a component`)
    n = figma.createComponentFromNode(n)
  }
  if (props.select) toSelect.push(n)
  return n
}

/**
 * A node created with auto layout hugs its content on any axis the props did
 * not size, as in the editor. Without this it keeps Figma's 100×100 default.
 */
function hugUnsized(n, props) {
  if (!('layoutMode' in n) || n.layoutMode === 'NONE') return
  if (!('width' in props) && !('layoutSizingHorizontal' in props)) n.layoutSizingHorizontal = 'HUG'
  if (!('height' in props) && !('layoutSizingVertical' in props)) n.layoutSizingVertical = 'HUG'
}

async function make(spec) {
  if (spec.type === 'FRAME') return figma.createFrame()
  if (spec.type === 'COMPONENT') return figma.createComponent()
  if (spec.type === 'SECTION') return figma.createSection()
  if (spec.type === 'RECTANGLE') return figma.createRectangle()
  if (spec.type === 'ELLIPSE') return figma.createEllipse()
  if (spec.type === 'TEXT') {
    await figma.loadFontAsync(DEFAULT_FONT)
    const t = figma.createText()
    t.fontName = DEFAULT_FONT
    return t
  }
  if (spec.type === 'INSTANCE') {
    const component = spec.componentKey ? await figma.importComponentByKeyAsync(spec.componentKey) : await nodeById(spec.componentId)
    if (component.type !== 'COMPONENT') throw new Error(`${component.id} is ${component.type}, not COMPONENT`)
    return component.createInstance()
  }
  throw new Error(`cannot create ${spec.type}`)
}

// Errors thrown by the host API may come from another realm, where `instanceof Error` is false.
const message = (error) => (error && typeof error.message === 'string' ? error.message : String(error))

/** Ends a call that changed the document: one undo step, then select and show what was asked for. */
function finish() {
  const selected = toSelect.filter((n) => !n.removed)
  toSelect = []
  try {
    // Only the current page can hold a selection; a node on another page is changed but not selected.
    const here = selected.filter((n) => pageOf(n) === figma.currentPage)
    if (here.length > 0) {
      figma.currentPage.selection = here
      figma.viewport.scrollAndZoomIntoView(here)
    }
  } catch {
    // The edit is done; failing to show it must not turn the answer into an error.
  }
  figma.commitUndo()
}

/** The page a node lives on. */
function pageOf(n) {
  let page = n
  while (page && page.type !== 'PAGE') page = page.parent
  return page
}

/** Runs each item, collecting per-item errors. */
async function each(items, label, fn) {
  const changed = []
  const errors = []
  for (const item of items) {
    try {
      changed.push(await fn(item))
    } catch (error) {
      errors.push(`${label(item)}: ${message(error)}`)
    }
  }
  finish()
  return { changed, errors }
}

/** A variable value as text: hex for colors, the variable name for aliases. */
function valueText(value, names) {
  if (value && typeof value === 'object' && value.type === 'VARIABLE_ALIAS') return `→ ${names.get(value.id) || value.id}`
  if (value && typeof value === 'object' && 'r' in value) {
    const ch = (x) => Math.round(x * 255).toString(16).padStart(2, '0').toUpperCase()
    return `#${ch(value.r)}${ch(value.g)}${ch(value.b)}${value.a !== undefined && value.a < 0.995 ? ch(value.a) : ''}`
  }
  return JSON.stringify(value)
}

// ---- live reads: the document in the shape of Figma's REST file JSON ----

/** Most nodes one read serializes; kit reads over REST instead when a file has more. */
const READ_LIMIT = 100000
/** Nodes that hold screens (a `PAGE` is `CANVAS` in REST). */
const CONTAINER_TYPES = new Set(['PAGE', 'SECTION', 'SLIDE_GRID', 'SLIDE_ROW'])
const STYLE_ROLES = { fill: 'fillStyleId', stroke: 'strokeStyleId', text: 'textStyleId', effect: 'effectStyleId', grid: 'gridStyleId' }
const STYLE_TYPES = { PAINT: 'FILL', TEXT: 'TEXT', EFFECT: 'EFFECT', GRID: 'GRID' }

const finite = (v) => (typeof v === 'number' && Number.isFinite(v) ? v : undefined)

function restPaints(list) {
  if (!Array.isArray(list)) return undefined
  return list.map((p) => {
    const paint = { type: p.type }
    if (p.visible === false) paint.visible = false
    if (typeof p.opacity === 'number' && p.opacity !== 1) paint.opacity = p.opacity
    if (p.color) paint.color = { r: p.color.r, g: p.color.g, b: p.color.b, a: 1 }
    return paint
  })
}

/** The text a node carries: text layers, FigJam notes and shapes with text, code blocks. */
function textOf(n) {
  if (n.type === 'TEXT') return n.characters
  if (n.type === 'CODE_BLOCK') return typeof n.code === 'string' ? n.code : undefined
  if ((n.type === 'STICKY' || n.type === 'SHAPE_WITH_TEXT') && n.text) return n.text.characters
  return undefined
}

/** What the structure view reads besides names and sizes. Values Figma leaves out of REST (defaults) are left out here too. */
async function styleFields(n, ctx) {
  const out = {}
  const fills = restPaints(n.fills)
  if (fills && fills.length) out.fills = fills
  const strokes = restPaints(n.strokes)
  if (strokes && strokes.length) {
    out.strokes = strokes
    const weight = finite(n.strokeWeight)
    if (weight !== undefined) out.strokeWeight = weight
  }
  const radius = finite(n.cornerRadius)
  if (radius) out.cornerRadius = radius
  if (finite(n.opacity) !== undefined && n.opacity !== 1) out.opacity = n.opacity
  if (Array.isArray(n.effects) && n.effects.length) {
    out.effects = n.effects.map((e) => {
      const effect = { type: e.type }
      if (e.visible === false) effect.visible = false
      if (finite(e.radius) !== undefined) effect.radius = e.radius
      return effect
    })
  }
  if (n.layoutMode && n.layoutMode !== 'NONE') {
    out.layoutMode = n.layoutMode
    for (const k of ['itemSpacing', 'paddingLeft', 'paddingRight', 'paddingTop', 'paddingBottom']) if (finite(n[k])) out[k] = n[k]
    for (const k of ['primaryAxisAlignItems', 'counterAxisAlignItems']) if (typeof n[k] === 'string' && n[k] !== 'MIN') out[k] = n[k]
  }
  for (const k of ['layoutSizingHorizontal', 'layoutSizingVertical']) if (typeof n[k] === 'string' && n[k] !== 'FIXED') out[k] = n[k]
  if (n.type === 'TEXT') {
    const style = {}
    if (n.fontName !== figma.mixed && n.fontName) style.fontFamily = n.fontName.family
    if (finite(n.fontWeight)) style.fontWeight = n.fontWeight
    if (finite(n.fontSize)) style.fontSize = n.fontSize
    const lh = n.lineHeight
    if (lh && lh !== figma.mixed) {
      if (lh.unit === 'PIXELS') style.lineHeightPx = lh.value
      else if (lh.unit === 'PERCENT' && finite(n.fontSize)) style.lineHeightPx = (lh.value / 100) * n.fontSize
    }
    out.style = style
  }
  const styles = {}
  for (const [role, prop] of Object.entries(STYLE_ROLES)) {
    const id = n[prop]
    if (typeof id === 'string' && id) {
      styles[role] = id
      ctx.styleIds.add(id)
    }
  }
  if (Object.keys(styles).length) out.styles = styles
  if (n.type === 'INSTANCE') {
    const main = await n.getMainComponentAsync()
    if (main) {
      out.componentId = main.id
      if (!ctx.components[main.id]) {
        const set = main.parent && main.parent.type === 'COMPONENT_SET' ? main.parent : undefined
        ctx.components[main.id] = { key: main.key, name: main.name, ...(set ? { componentSetId: set.id } : {}) }
        if (set) ctx.componentSets[set.id] = { key: set.key, name: set.name }
      }
    }
  }
  return out
}

/** One node as REST names it. `levels` is how many levels below it are included (undefined: all). */
async function restNode(n, ctx, levels) {
  if (++ctx.count > READ_LIMIT) throw new Error(`more than ${READ_LIMIT} nodes: too many to read live`)
  const out = { id: n.id, name: n.name, type: n.type === 'PAGE' ? 'CANVAS' : n.type }
  if (n.visible === false) out.visible = false
  if (ctx.detail !== 'outline') {
    const text = textOf(n)
    if (typeof text === 'string') out.characters = text
  }
  const box = n.absoluteBoundingBox
  if (box) out.absoluteBoundingBox = { x: box.x, y: box.y, width: box.width, height: box.height }
  if (ctx.detail === 'full') Object.assign(out, await styleFields(n, ctx))
  const open = levels === undefined || levels > 0
  const wanted = ctx.detail !== 'outline' || CONTAINER_TYPES.has(n.type)
  if (open && wanted && 'children' in n) {
    // With dynamic-page access a page's children are there only after the page is loaded.
    if (n.type === 'PAGE' && typeof n.loadAsync === 'function') await n.loadAsync()
    out.children = []
    for (const child of n.children) out.children.push(await restNode(child, ctx, levels === undefined ? undefined : levels - 1))
  }
  return out
}

/** Names and types of the style ids the nodes used. */
async function restStyles(ids) {
  const styles = {}
  for (const id of ids) {
    const style = await figma.getStyleByIdAsync(id)
    if (style) styles[id] = { key: style.key, name: style.name, styleType: STYLE_TYPES[style.type] || style.type, description: style.description || '' }
  }
  return styles
}


const methods = {
  async info() {
    const selection = figma.currentPage.selection
    return {
      fileKey: figma.fileKey ?? null,
      fileName: figma.root.name,
      page: { id: figma.currentPage.id, name: figma.currentPage.name },
      user: figma.currentUser ? figma.currentUser.name : null,
      selection: selection.length,
      selected: selection.slice(0, SELECTION_LIMIT).map((n) => ({
        ...summary(n),
        width: 'width' in n ? Math.round(n.width) : undefined,
        height: 'height' in n ? Math.round(n.height) : undefined,
      })),
      pluginVersion: VERSION,
      protocol: PROTOCOL,
    }
  },
  props: ({ edits }) =>
    each(edits, (e) => e.id, async (e) => summary(await apply(await nodeById(e.id), e.props))),
  async create({ parent, nodes }) {
    const target = parent ? await nodeById(parent) : figma.currentPage
    const changed = []
    const errors = []
    // A spec may carry `children`, built inside it, so a whole tree is one call and one undo step.
    const build = async (spec, into, depth) => {
      if (spec.type === 'COMPONENT_SET') return buildSet(spec, into, depth)
      let n
      try {
        n = await make(spec)
        into.appendChild(n)
        n = await apply(n, spec.props || {})
        hugUnsized(n, spec.props || {})
      } catch (error) {
        if (n && !n.removed) n.remove()
        const name = spec.props && spec.props.name ? ` "${spec.props.name}"` : ''
        errors.push(`${spec.type}${name}: ${message(error)}`)
        return undefined
      }
      const entry = { ...summary(n), depth }
      changed.push(entry)
      for (const child of spec.children || []) await build(child, n, depth + 1)
      return entry
    }
    // Variants are built as components first, then combined; the set is listed before them.
    const buildSet = async (spec, into, depth) => {
      const at = changed.length
      const parts = []
      for (const child of spec.children || []) {
        if (child.type !== 'COMPONENT') {
          errors.push(`COMPONENT_SET: children must be COMPONENT, got ${child.type}`)
          continue
        }
        const entry = await build(child, into, depth + 1)
        if (entry) parts.push(await nodeById(entry.id))
      }
      if (parts.length === 0) {
        errors.push('COMPONENT_SET: no variants were created')
        return undefined
      }
      try {
        const set = figma.combineAsVariants(parts, into)
        await apply(set, spec.props || {})
        hugUnsized(set, spec.props || {})
        const entry = { ...summary(set), depth }
        changed.splice(at, 0, entry)
        return entry
      } catch (error) {
        errors.push(`COMPONENT_SET: ${message(error)}`)
        return undefined
      }
    }
    for (const spec of nodes) await build(spec, target, 0)
    finish()
    return { changed, errors }
  },
  delete: ({ ids }) =>
    each(ids, (id) => id, async (id) => {
      const n = await nodeById(id)
      const s = summary(n)
      n.remove()
      return s
    }),
  async variables() {
    const collections = await figma.variables.getLocalVariableCollectionsAsync()
    const variables = await figma.variables.getLocalVariablesAsync()
    const names = new Map(variables.map((v) => [v.id, v.name]))
    return collections.map((c) => ({
      name: c.name,
      modes: c.modes.map((m) => m.name),
      variables: variables
        .filter((v) => v.variableCollectionId === c.id)
        .map((v) => ({ name: v.name, type: v.resolvedType, values: c.modes.map((m) => valueText(v.valuesByMode[m.modeId], names)) })),
    }))
  },
  /**
   * The document as REST file JSON, so kit reads it like a downloaded file. `detail`: `pages`
   * (page names only), `outline` (screens, no contents), `text` (names, sizes and text) or
   * `full` (everything the structure view reads). `ids` limits it to those nodes, each with
   * the chain of parents above it; without them every page is read. `depth` counts levels below each node.
   */
  async read({ ids, detail = 'full', depth }) {
    const ctx = { detail, count: 0, styleIds: new Set(), components: {}, componentSets: {} }
    const document = { id: figma.root.id, name: figma.root.name, type: 'DOCUMENT', children: [] }
    if (detail === 'pages') {
      document.children = figma.root.children.map((p) => ({ id: p.id, name: p.name, type: 'CANVAS' }))
    } else if (!ids) {
      for (const page of figma.root.children) document.children.push(await restNode(page, ctx, depth))
    } else {
      const nodes = []
      for (const id of ids) {
        const n = await figma.getNodeByIdAsync(id)
        if (n && !n.removed) nodes.push(n)
      }
      const inside = (n, of) => {
        for (let up = n.parent; up; up = up.parent) if (up === of) return true
        return false
      }
      // A node inside another requested node is part of that one's subtree.
      const tops = nodes.filter((n, i) => nodes.indexOf(n) === i && !nodes.some((other) => other !== n && inside(n, other)))
      const placed = new Map([[figma.root.id, document]])
      for (const n of tops) {
        const page = pageOf(n)
        if (page && typeof page.loadAsync === 'function') await page.loadAsync()
        let entry = await restNode(n, ctx, depth)
        for (let up = n.parent; up; up = up.parent) {
          const known = placed.get(up.id)
          if (known) {
            known.children.push(entry)
            break
          }
          const parent = { id: up.id, name: up.name, type: up.type === 'PAGE' ? 'CANVAS' : up.type, children: [entry] }
          if (up.visible === false) parent.visible = false
          placed.set(up.id, parent)
          entry = parent
        }
      }
    }
    const answer = { name: figma.root.name, document }
    const styles = await restStyles(ctx.styleIds)
    if (Object.keys(styles).length) answer.styles = styles
    if (Object.keys(ctx.components).length) answer.components = ctx.components
    if (Object.keys(ctx.componentSets).length) answer.componentSets = ctx.componentSets
    return answer
  },
  async exec({ code }) {
    const run = new Function('figma', `return (async () => {\n${code}\n})()`)
    let value
    try {
      value = await run(figma)
    } finally {
      // Changes made before an error are still one undo step of their own.
      figma.commitUndo()
    }
    return { value: value === undefined ? null : JSON.parse(JSON.stringify(value)) }
  },
  /** A picture of the node as it is now in the editor, longest side `maxEdge`. */
  async render({ id, maxEdge, format }) {
    const n = await nodeById(id)
    if (!('exportAsync' in n) || !('width' in n)) throw new Error(`${n.id} (${n.type}) cannot be exported`)
    const scale = Math.min(2, maxEdge / Math.max(n.width, n.height))
    const bytes = await n.exportAsync({ format: format === 'jpg' ? 'JPG' : 'PNG', constraint: { type: 'SCALE', value: scale } })
    return { data: figma.base64Encode(bytes), width: Math.round(n.width * scale), height: Math.round(n.height * scale), name: n.name }
  },
}

/** One request at a time: calls share `toSelect` and each must be one undo step. */
let queue = Promise.resolve()

async function handle(msg) {
  const { port, id, method, params } = msg
  const handler = methods[method]
  try {
    if (!handler) throw new Error(`unknown method "${method}"`)
    const result = await handler(params || {})
    figma.ui.postMessage({ type: 'response', port, id, result })
  } catch (error) {
    toSelect = []
    figma.ui.postMessage({ type: 'response', port, id, error: message(error) })
  }
}

figma.ui.onmessage = (msg) => {
  if (!msg || msg.type !== 'request') return undefined
  queue = queue.then(() => handle(msg))
  return queue
}
