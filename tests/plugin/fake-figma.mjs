import { readFileSync } from 'node:fs'
import { createContext, runInContext } from 'node:vm'

/**
 * Just enough of Figma's Plugin API to run plugin/code.js in Node. It keeps
 * Figma's rules that matter to kit: text needs its fonts loaded, removed nodes
 * stay removed, variants must be components.
 *
 * Props the plugin sets that the fake does not model (padding, opacity, …)
 * land on the node as plain properties.
 */
export class FakeNode {
  children = []
  parent = undefined
  removed = false
  name
  width = 100
  height = 100
  fills = []
  strokes = []
  effects = []
  layoutMode = 'NONE'
  layoutSizingHorizontal = 'FIXED'
  layoutSizingVertical = 'FIXED'
  characters = ''
  fontName = { family: 'Inter', style: 'Regular' }
  /** setRange* calls, as [method, start, end, value]. */
  ranges = []

  constructor(fake, id, type) {
    this.fake = fake
    this.id = id
    this.type = type
    this.name = type.charAt(0) + type.slice(1).toLowerCase()
    fake.nodes.set(id, this)
    // Like Figma, leaf nodes have no `children`.
    if (['TEXT', 'RECTANGLE', 'ELLIPSE'].includes(type)) delete this.children
    if (type === 'TEXT') {
      // Figma refuses text changes until every font of the node is loaded.
      const guard = (key) => {
        let value = this[key]
        Object.defineProperty(this, key, {
          get: () => value,
          set: (v) => {
            fake.needFont(this.fontName)
            if (key === 'fontName') fake.needFont(v)
            value = v
          },
        })
      }
      guard('characters')
      guard('fontName')
      for (const m of ['FontName', 'FontSize', 'Fills', 'TextDecoration', 'TextCase', 'LetterSpacing', 'Hyperlink']) {
        this[`setRange${m}`] = (s, e, v) => {
          fake.needFont(this.fontName)
          if (m === 'FontName') fake.needFont(v)
          this.ranges.push([m, s, e, v])
        }
      }
    }
  }

  appendChild(child) {
    child.detach()
    child.parent = this
    this.children.push(child)
  }

  insertChild(index, child) {
    child.detach()
    child.parent = this
    this.children.splice(index, 0, child)
  }

  detach() {
    if (this.parent) this.parent.children = this.parent.children.filter((c) => c !== this)
    this.parent = undefined
  }

  remove() {
    this.detach()
    this.removed = true
  }

  resize(w, h) {
    this.width = w
    this.height = h
  }

  getRangeAllFontNames() {
    return [this.fontName]
  }

  async getMainComponentAsync() {
    return this.mainComponent ?? null
  }

  createInstance() {
    return this.fake.create('INSTANCE')
  }
}

export class FakeFigma {
  nodes = new Map()
  loadedFonts = new Set()
  /** Messages the plugin posted, as { id, result?, error? }. */
  posted = []
  /** `figma.ui`; the plugin sets `onmessage` on it when it loads. */
  ui
  undoSteps = 0
  zoomedTo = []
  /** Every scrollAndZoomIntoView, as lists of ids. */
  zooms = []
  variables = { collections: [], variables: [] }
  #next = 1
  page
  /** The `figma` global the plugin sees. */
  api

  constructor() {
    this.page = new FakeNode(this, '0:1', 'PAGE')
    this.page.name = 'Page 1'
    // Like Figma: only nodes of the page itself can be selected.
    let selection = []
    Object.defineProperty(this.page, 'selection', {
      get: () => selection,
      set: (nodes) => {
        for (const n of nodes) {
          let up = n
          while (up && up !== this.page) up = up.parent
          if (!up) throw new Error('selection: node is not on the current page')
        }
        selection = nodes
      },
    })
    /** A page that is not the current one, for nodes on other pages. */
    this.otherPage = new FakeNode(this, '0:2', 'PAGE')
    this.otherPage.loadAsync = async () => void (this.otherPage.loaded = true)
    this.otherPage.name = 'Page 2'
    // Pages count the times they were loaded, so a test can see that only the needed one was.
    this.page.loads = 0
    this.otherPage.loads = 0
    const loadOnce = (page) => async () => void ((page.loads += 1), (page.loaded = true))
    this.page.loadAsync = loadOnce(this.page)
    this.otherPage.loadAsync = loadOnce(this.otherPage)
    this.root = { id: '0:0', name: 'Test file', type: 'DOCUMENT', children: [this.page, this.otherPage] }
    this.page.parent = this.root
    this.otherPage.parent = this.root
    /** Styles by id, for `getStyleByIdAsync`. */
    this.styles = new Map()
    const self = this
    this.ui = { postMessage: (m) => void this.posted.push(m) }
    const ui = this.ui
    this.api = {
      mixed: Symbol('mixed'),
      fileKey: 'KEY123',
      root: this.root,
      currentUser: { name: 'Ada' },
      get currentPage() {
        return self.page
      },
      ui,
      showUI: () => undefined,
      getNodeByIdAsync: async (id) => {
        const n = this.nodes.get(id)
        return n && !n.removed ? n : null
      },
      getStyleByIdAsync: async (id) => this.styles.get(id) ?? null,
      loadFontAsync: async (f) => {
        if (f.family === 'Missing') throw new Error(`font ${f.family} ${f.style} not available`)
        this.loadedFonts.add(`${f.family}/${f.style}`)
      },
      createFrame: () => this.create('FRAME'),
      createComponent: () => this.create('COMPONENT'),
      createSection: () => this.create('SECTION'),
      createRectangle: () => this.create('RECTANGLE'),
      createEllipse: () => this.create('ELLIPSE'),
      createText: () => this.create('TEXT'),
      createImage: (bytes) => ({ hash: `img-${bytes.length}` }),
      base64Decode: (s) => new Uint8Array(Buffer.from(s, 'base64')),
      base64Encode: (b) => Buffer.from(b).toString('base64'),
      combineAsVariants: (parts, parent) => {
        if (parts.some((p) => p.type !== 'COMPONENT')) throw new Error('combineAsVariants needs components')
        const set = this.create('COMPONENT_SET')
        parent.appendChild(set)
        for (const p of parts) set.appendChild(p)
        return set
      },
      createComponentFromNode: (n) => {
        const c = this.create('COMPONENT')
        c.name = n.name
        const parent = n.parent
        const index = parent.children.indexOf(n)
        for (const child of [...n.children]) c.appendChild(child)
        n.remove()
        parent.insertChild(index, c)
        return c
      },
      commitUndo: () => this.undoSteps++,
      viewport: {
        scrollAndZoomIntoView: (ns) => {
          this.zoomedTo = Array.from(ns, (n) => n.id)
          this.zooms.push(this.zoomedTo)
        },
      },
      variables: {
        getLocalVariableCollectionsAsync: async () => this.variables.collections,
        getLocalVariablesAsync: async () => this.variables.variables,
      },
    }
    const context = createContext({ figma: this.api, __html__: '', console })
    runInContext(readFileSync(new URL('../../plugin/code.js', import.meta.url), 'utf8'), context)
  }

  create(type) {
    return new FakeNode(this, `9:${this.#next++}`, type)
  }

  needFont(f) {
    if (!this.loadedFonts.has(`${f.family}/${f.style}`)) throw new Error(`font ${f.family} ${f.style} not loaded`)
  }

  /**
   * Sends a request as kit does and returns the plugin's answer; for changes,
   * { changed: [{ id, type, name, depth? }], errors: [string] }.
   */
  async call(method, params = {}) {
    const id = this.posted.length + 1
    await this.ui.onmessage({ type: 'request', port: 7380, id, method, params })
    const answer = this.posted.find((p) => p.id === id)
    if (answer.error !== undefined) throw new Error(answer.error)
    // figma.ui.postMessage clones the answer, which also turns the plugin's
    // objects (made in the vm context) into this realm's, as assert/strict needs.
    return structuredClone(answer.result)
  }

  /**
   * The node with this id. Values the plugin set on it (fills, effects,
   * selection) come from the vm context: clone or copy them before deepEqual.
   */
  node(id) {
    return this.nodes.get(id)
  }
}
