import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import vm from 'node:vm';

const HTML_FILES = [
  { name: 'console.html (built-in web)', path: 'src/web/console.html' },
  { name: 'index.html (desktop harness)', path: 'harness/ui/index.html' },
];

const REQUIRED_MARKERS = [
  'id="pgDropZone"',
  'data-testid="pg-drop-zone"',
  'id="pgAttachNotice"',
  'data-testid="pg-attach-notice"',
  'id="pgAttachmentBar"',
  'data-testid="pg-attachment-bar"',
  'data-testid="pg-att-chip"',
  'data-testid="pg-att-remove"',
  'id="pgClearAttBtn"',
  'data-testid="pg-clear-att-btn"',
  'id="pgFileInput"',
  'data-testid="pg-file-input"',
  'id="pgAttachBtn"',
  'data-testid="pg-attach-btn"',
  'id="pgInput"',
  'data-testid="pg-input"',
  'id="pgSendBtn"',
  'data-testid="pg-send-btn"',
];

function loadConsoleSandbox(htmlPath) {
  const html = fs.readFileSync(htmlPath, 'utf8');
  const scripts = html.match(/<script>([\s\S]*?)<\/script>/g);
  assert.ok(scripts && scripts.length >= 1, `${htmlPath} should contain inline <script>`);
  const code = scripts[scripts.length - 1].replace(/^<script>/, '').replace(/<\/script>$/, '');

  const elements = new Map();
  const makeEl = (id = '') => {
    const el = {
      id,
      style: {},
      className: '',
      classList: {
        _set: new Set(),
        add(...cs) { cs.forEach((c) => this._set.add(c)); },
        remove(...cs) { cs.forEach((c) => this._set.delete(c)); },
        toggle(c, force) {
          if (force === undefined) {
            if (this._set.has(c)) this._set.delete(c); else this._set.add(c);
          } else if (force) this._set.add(c); else this._set.delete(c);
        },
        contains(c) { return this._set.has(c); },
      },
      addEventListener() {},
      querySelectorAll() { return []; },
      querySelector() { return makeEl(); },
      appendChild(child) { this.children.push(child); return child; },
      remove() {},
      focus() {},
      click() {},
      setAttribute() {},
      getAttribute() { return ''; },
      innerHTML: '',
      textContent: '',
      value: '',
      checked: false,
      disabled: false,
      dataset: {},
      children: [],
    };
    return el;
  };

  const getEl = (id) => {
    if (!elements.has(id)) elements.set(id, makeEl(id));
    return elements.get(id);
  };

  class MockFileReader {
    readAsDataURL(file) {
      queueMicrotask(() => {
        const mime = file._dataMime || file.type || 'application/octet-stream';
        const b64 = file._b64 || Buffer.from(file._bytes || 'hello').toString('base64');
        this.result = `data:${mime};base64,${b64}`;
        if (typeof this.onload === 'function') this.onload();
      });
    }
  }

  const ctx = {
    window: {},
    __TAURI__: {
      core: { invoke: async () => ({}) },
      event: { listen: async () => () => {} },
    },
    document: {
      getElementById: getEl,
      querySelector: () => makeEl(),
      querySelectorAll: () => [],
      createElement: () => makeEl(),
      addEventListener() {},
      body: makeEl('body'),
      documentElement: makeEl('html'),
    },
    localStorage: { getItem: () => null, setItem() {}, removeItem() {} },
    navigator: { clipboard: {} },
    location: { origin: 'http://127.0.0.1:14328', protocol: 'http:', host: '127.0.0.1:14328' },
    fetch: async () => ({ ok: true, json: async () => ({}), text: async () => '' }),
    setInterval: () => 0,
    clearInterval: () => {},
    setTimeout: () => 0,
    clearTimeout: () => {},
    console,
    URL,
    Blob,
    FileReader: MockFileReader,
  };
  ctx.window = ctx;
  ctx.globalThis = ctx;

  vm.runInNewContext(code, ctx);
  assert.ok(ctx.__pgMultimodal, `${htmlPath} must expose window.__pgMultimodal`);
  return { api: ctx.__pgMultimodal, elements, getEl };
}

for (const { name, path: htmlPath } of HTML_FILES) {
  test(`[AC6] ${name}: contains all §2.2 control IDs and data-testid markers`, () => {
    const html = fs.readFileSync(htmlPath, 'utf8');
    for (const marker of REQUIRED_MARKERS) {
      assert.ok(html.includes(marker), `${htmlPath} missing marker: ${marker}`);
    }
  });

  test(`[AC6] ${name}: inferMimeFromFile handles all whitelisted extensions when file.type is empty`, () => {
    const { api } = loadConsoleSandbox(htmlPath);
    const cases = [
      ['shot.png', 'image/png'],
      ['photo.jpg', 'image/jpeg'],
      ['photo.jpeg', 'image/jpeg'],
      ['pic.webp', 'image/webp'],
      ['anim.gif', 'image/gif'],
      ['doc.pdf', 'application/pdf'],
      ['note.txt', 'text/plain'],
      ['readme.md', 'text/markdown'],
      ['table.csv', 'text/csv'],
      ['data.json', 'application/json'],
      ['page.html', 'text/html'],
      ['feed.xml', 'application/xml'],
      ['report.docx', 'application/vnd.openxmlformats-officedocument.wordprocessingml.document'],
      ['sheet.xlsx', 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet'],
    ];
    for (const [filename, expected] of cases) {
      const got = api.inferMimeFromFile(filename, '');
      assert.equal(got, expected, `${name}: ${filename} expected ${expected}, got ${got}`);
    }
    // image/jpg alias normalization
    assert.equal(api.inferMimeFromFile('a.jpg', 'image/jpg'), 'image/jpeg');
    // Unsupported extensions should not resolve to a whitelisted MIME
    const badExe = api.inferMimeFromFile('evil.exe', '');
    assert.ok(!badExe || badExe === '', `${name}: .exe should not map to whitelisted MIME, got ${badExe}`);
  });

  test(`[AC6] ${name}: buildPlaygroundUserContent builds OpenAI & Anthropic multimodal and pure-text payloads`, () => {
    const { api } = loadConsoleSandbox(htmlPath);
    const pngAtt = {
      name: 'demo.png',
      mime: 'image/png',
      kind: 'image',
      isImage: true,
      base64: 'iVBORw0KGgo=',
      dataUrl: 'data:image/png;base64,iVBORw0KGgo=',
      size: 8,
    };
    const pdfAtt = {
      name: 'spec.pdf',
      mime: 'application/pdf',
      kind: 'document',
      isImage: false,
      base64: 'JVBERi0xLjQ=',
      dataUrl: 'data:application/pdf;base64,JVBERi0xLjQ=',
      size: 8,
    };

    // 1. Pure text backward compatibility
    assert.equal(api.buildPlaygroundUserContent('openai', 'hello world', []), 'hello world');
    assert.equal(api.buildPlaygroundUserContent('anthropic', 'hello world', []), 'hello world');

    // 2. OpenAI mixed text + image + document
    const oaiMixed = api.buildPlaygroundUserContent('openai', '请分析附件', [pngAtt, pdfAtt]);
    assert.ok(Array.isArray(oaiMixed), 'OpenAI multimodal content must be array');
    assert.ok(oaiMixed.some((p) => p.type === 'text' && p.text === '请分析附件'));
    assert.ok(oaiMixed.some((p) => p.type === 'image_url' && p.image_url?.url === pngAtt.dataUrl));
    assert.ok(oaiMixed.some((p) => p.type === 'file' && p.file?.filename === 'spec.pdf' && p.file?.file_data === pdfAtt.dataUrl));

    // 3. OpenAI pure attachment (no text)
    const oaiPure = api.buildPlaygroundUserContent('openai', '', [pngAtt]);
    assert.ok(Array.isArray(oaiPure) && oaiPure.length === 1);
    assert.equal(oaiPure[0].type, 'image_url');

    // 4. Anthropic mixed text + image + document
    const antMixed = api.buildPlaygroundUserContent('anthropic', '看图说话', [pngAtt, pdfAtt]);
    assert.ok(Array.isArray(antMixed), 'Anthropic multimodal content must be array');
    assert.ok(antMixed.some((p) => p.type === 'text' && p.text === '看图说话'));
    assert.ok(antMixed.some((p) => p.type === 'image' && p.source?.type === 'base64' && p.source?.media_type === 'image/png' && p.source?.data === pngAtt.base64));
    assert.ok(antMixed.some((p) => p.type === 'document' && p.title === 'spec.pdf' && p.source?.type === 'base64' && p.source?.media_type === 'application/pdf' && p.source?.data === pdfAtt.base64));

    // 5. Anthropic pure attachment (no text)
    const antPure = api.buildPlaygroundUserContent('anthropic', '', [pdfAtt]);
    assert.ok(Array.isArray(antPure) && antPure.length === 1);
    assert.equal(antPure[0].type, 'document');
  });

  test(`[AC6] ${name}: addPlaygroundFiles validates whitelist, empty, >20MB, >40MB total, >10 count with non-blocking notice`, async () => {
    const { api, getEl } = loadConsoleSandbox(htmlPath);
    api.clearPgAttachments();
    assert.equal(api.getPendingAttachments().length, 0);

    // Valid add
    await api.addPlaygroundFiles([
      { name: 'a.png', type: 'image/png', size: 100, _bytes: 'pngdata' },
      { name: 'b.md', type: '', size: 50, _bytes: '# title' },
    ], '选择');
    assert.equal(api.getPendingAttachments().length, 2);

    // Unsupported format rejected without corrupting existing list
    await api.addPlaygroundFiles([{ name: 'bad.exe', type: 'application/x-msdownload', size: 100 }], '选择');
    assert.equal(api.getPendingAttachments().length, 2);
    assert.ok(getEl('pgAttachNotice').textContent.length > 0, 'should show non-blocking notice for unsupported format');

    // Empty file rejected
    await api.addPlaygroundFiles([{ name: 'empty.txt', type: 'text/plain', size: 0 }], '选择');
    assert.equal(api.getPendingAttachments().length, 2);

    // Single file > 20MB rejected
    await api.addPlaygroundFiles([{ name: 'huge.png', type: 'image/png', size: 20 * 1024 * 1024 + 1 }], '选择');
    assert.equal(api.getPendingAttachments().length, 2);

    // Total size > 40MB rejected
    api.clearPgAttachments();
    await api.addPlaygroundFiles([
      { name: 'p1.pdf', type: 'application/pdf', size: 18 * 1024 * 1024, _b64: 'JVBERi0xLjQ=' },
      { name: 'p2.pdf', type: 'application/pdf', size: 18 * 1024 * 1024, _b64: 'JVBERi0xLjQ=' },
      { name: 'p3.pdf', type: 'application/pdf', size: 10 * 1024 * 1024, _b64: 'JVBERi0xLjQ=' },
    ], '选择');
    assert.equal(api.getPendingAttachments().length, 2, '3rd file pushing total over 40MB must be rejected');

    // Count > 10 rejected
    api.clearPgAttachments();
    const eleven = Array.from({ length: 11 }, (_, i) => ({
      name: `f${i}.txt`,
      type: 'text/plain',
      size: 10,
      _bytes: `file ${i}`,
    }));
    await api.addPlaygroundFiles(eleven, '拖放');
    assert.equal(api.getPendingAttachments().length, 10, 'must cap at 10 attachments');

    api.clearPgAttachments();
    assert.equal(api.getPendingAttachments().length, 0);
  });
}
