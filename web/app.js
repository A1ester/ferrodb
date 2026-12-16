'use strict';

const $ = id => document.getElementById(id);
const all = selector => document.querySelectorAll(selector);
const number = n => Number(n).toLocaleString('en-US', { maximumFractionDigits: 3 });
const micros = n => n >= 1000 ? number(n / 1000) + ' ms' : number(n) + ' µs';
const plural = (n, word) => number(n) + ' ' + word + (n === 1 ? '' : 's');

function element(tag, cls, text) {
  const item = document.createElement(tag);
  if (cls) item.className = cls;
  if (text !== undefined) item.textContent = text;
  return item;
}

function vector(tag, attrs, text) {
  const item = document.createElementNS('http://www.w3.org/2000/svg', tag);
  for (const [name, value] of Object.entries(attrs)) item.setAttribute(name, value);
  if (text !== undefined) item.textContent = text;
  return item;
}

const icons = {
  db: 'M3 6a9 3.5 0 1 0 18 0a9 3.5 0 1 0-18 0M3 6v12a9 3.5 0 0 0 18 0V6M3 12a9 3.5 0 0 0 18 0',
  run: 'M6 3l15 9-15 9Z',
  flow: 'M3 3h8v6H3zM13 15h8v6h-8zM7 9v9h6',
  sample: 'M3 6a8 3 0 1 0 16 0a8 3 0 1 0-16 0M3 6v12q1 3 8 3M19 6v5M3 12q2 3 8 3M17 14v8m-4-4h8',
  gauge: 'M4 19a10 10 0 1 1 16 0ZM12 15l4-6M11 15a1 1 0 1 0 2 0a1 1 0 1 0-2 0',
  moon: 'M21 13A9 9 0 0 1 11 3a9 9 0 1 0 10 10Z',
  sun: 'M7 12a5 5 0 1 0 10 0a5 5 0 1 0-10 0M12 1v2m0 18v2M1 12h2m18 0h2M4 4l1 1m14 14 1 1M4 20l1-1M19 5l1-1',
  refresh: 'M20 9a8 8 0 0 0-14-3L3 9m0-5v5h5m-4 6a8 8 0 0 0 14 3l3-3m0 5v-5h-5',
  search: 'M3 10a7 7 0 1 0 14 0a7 7 0 1 0-14 0M15 15l6 6',
  arrow: 'M4 12h16m-6-6 6 6-6 6',
  sidebar: 'M3 4h18v16H3zM10 4v16',
  plus: 'M5 12h14M12 5v14', minus: 'M5 12h14', close: 'M6 6l12 12M18 6 6 18',
  history: 'M3 10a9 9 0 1 1 1 7M3 4v6h6M12 7v6l3 2',
  down: 'M5 9l7 7 7-7', right: 'M9 5l7 7-7 7', left: 'M15 5l-7 7 7 7',
  table: 'M3 4h18v16H3zM3 9h18M3 14.5h18M9 9v11',
  tree: 'M9 3h6v5H9zM3 16h6v5H3zM15 16h6v5h-6zM12 8v4M6 16v-4h12v4',
  memory: 'M2 6h20v12H2zM6 9v4m4-4v4m4-4v4m4-4v4M5 18v2m4-2v2m6-2v2m4-2v2',
  copy: 'M8 8h13v13H8zM4 16H3V3h13v1',
  fit: 'M3 9V3h6m6 0h6v6m0 6v6h-6m-6 0H3v-6',
  save: 'M4 3h12l5 5v13H3V3zM7 3v6h9V3M7 21v-8h10v8',
  check: 'M4 12l5 5L20 6',
  column: 'M6 4h12v16H6zM6 9h12',
  key: 'M12 8a5 5 0 1 0 10 0a5 5 0 1 0-10 0M14 12 4 22m2-2-3-3m7-1-3-3',
  document: 'M5 3h9l5 5v13H5zM13 3v6h6M9 13h6m-6 4h4',
  page: 'M3 3h18v18H3zM3 8h18M8 8v13M12 12h5m-5 4h5',
  log: 'M4 3h16v18H4zM8 8h1m3 0h4m-8 4h1m3 0h4m-8 4h1m3 0h4',
  undo: 'M9 5 3 11l6 6M4 11h10a6 6 0 0 1 6 6v2',
  error: 'M2 12a10 10 0 1 0 20 0a10 10 0 1 0-20 0M12 7v6m0 4v.1'
};
function drawIcon(target, name) {
  const svg = vector('svg', {viewBox: '0 0 24 24', 'aria-hidden': 'true'});
  svg.append(vector('path', {d: icons[name]}));
  target.dataset.icon = name;
  target.replaceChildren(svg);
  return target;
}
const icon = name => drawIcon(element('i'), name);
all('i[data-icon]').forEach(item => drawIcon(item, item.dataset.icon));

function button(label, glyph, action, cls) {
  const item = element('button', cls);
  if (glyph) item.append(icon(glyph));
  if (item.classList.contains('icon-button')) {
    item.setAttribute('aria-label', label);
    item.title = label;
  } else item.append(label);
  item.onclick = action;
  return item;
}
function empty(where, glyph, title, detail, ...actions) {
  const box = element('div', 'empty' + (glyph === 'error' ? ' problem' : ''));
  box.append(icon(glyph), element('strong', '', title));
  if (detail) box.append(element('p', '', detail));
  if (actions.length) {
    const row = element('div', 'row');
    row.append(...actions);
    box.append(row);
  }
  where.replaceChildren(box);
}
let toastTimer;
function notify(text, error = false) {
  clearTimeout(toastTimer);
  $('toast').className = error ? 'error' : '';
  $('toast').textContent = text;
  $('toast').hidden = false;
  toastTimer = setTimeout(() => $('toast').hidden = true, error ? 5500 : 2300);
}
function activity(text, glyph = 'check') {
  $('activity').className = glyph === 'error' ? 'error' : '';
  $('activity').replaceChildren(icon(glyph), text);
}
function readLocal(key, fallback) {
  try { return JSON.parse(localStorage.getItem('ferro.' + key)) ?? fallback; }
  catch { return fallback; }
}
function saveLocal(key, value) {
  try { localStorage.setItem('ferro.' + key, JSON.stringify(value)); }
  catch { /* Storage can be unavailable in private windows. */ }
}
function theme(dark) {
  document.documentElement.dataset.theme = dark ? 'dark' : 'light';
  $('theme').replaceChildren(icon(dark ? 'sun' : 'moon'));
  $('theme').title = dark ? 'Switch to light theme' : 'Switch to dark theme';
}
theme(readLocal('dark', false));
$('theme').onclick = () => {
  const dark = document.documentElement.dataset.theme !== 'dark';
  theme(dark);
  saveLocal('dark', dark);
};

const mobile = window.matchMedia('(max-width:760px)');
document.body.classList.toggle('collapsed', mobile.matches);
mobile.onchange = () => document.body.classList.toggle('collapsed', mobile.matches);
$('sidebar').onclick = () => document.body.classList.toggle('collapsed');
document.addEventListener('pointerdown', event => {
  if (!event.target.closest('#history, #history-toggle')) showHistory(false);
  if (mobile.matches && !event.target.closest('#explorer, #sidebar')) document.body.classList.add('collapsed');
});
document.addEventListener('keydown', event => {
  if (event.key === 'Escape') {
    showHistory(false);
    if (mobile.matches) document.body.classList.add('collapsed');
  }
});
for (const horizontal of [true, false]) {
  const grip = $(horizontal ? 'h-split' : 'v-split');
  grip.onpointerdown = event => {
    event.preventDefault();
    grip.setPointerCapture(event.pointerId);
    grip.classList.add('resizing');
  };
  grip.onpointermove = event => {
    if (!grip.hasPointerCapture(event.pointerId)) return;
    const root = document.documentElement.style;
    if (horizontal) {
      const {top, height} = $('workspace').getBoundingClientRect();
      const fraction = Math.min(.82, Math.max(.15, (event.clientY - top) / height));
      root.setProperty('--editor', fraction * 100 + '%');
    } else root.setProperty('--side', Math.max(180, Math.min(460, event.clientX)) + 'px');
  };
  grip.onlostpointercapture = () => grip.classList.remove('resizing');
}

let tables = [], current = '', selectedIndex = '', view = 'grid', running = false;
let results = [], result, failure, page = 0, filtered = [], filteredText = '';
let recent = [], dbPath = '', defaultOrder;
const sql = $('sql');
const tableByName = name => tables.find(t => t.name.toLowerCase() === name.toLowerCase());
const previewSql = name => 'SELECT *\nFROM ' + name + '\nORDER BY ' + tableByName(name).columns.find(c => c.primary).name + '\nLIMIT 100;';

//A reload retains the transaction owner, but independent windows use separate sessions.
function sessionId() {
  const id = Array.from(crypto.getRandomValues(new Uint8Array(16)), b => b.toString(16).padStart(2,'0')).join('');
  try {
    const previous = sessionStorage.getItem('ferro.session');
    if (previous && performance.getEntriesByType('navigation')[0]?.type === 'reload') return previous;
    sessionStorage.setItem('ferro.session', id);
  } catch { /* Storage can be disabled. */ }
  return id;
}
const sessionPrefix = sessionId();
const states = {A:{}, B:{}};
let sessionName = 'A', sessionVersion = 0;
async function api(endpoint, body, name = sessionName) {
  const options = {headers: {'X-Ferro-Session': sessionPrefix + '.' + name}};
  if (body !== undefined) {
    options.method = 'POST';
    options.headers['Content-Type'] = 'application/json';
    if (wal?.state === 'active' && wal.owned && endpoint !== 'benchmark') {
      options.headers['X-Ferro-Tx'] = String(wal.tx_id);
    }
    options.body = JSON.stringify(body);
  }
  let response;
  try { response = await fetch('/api/' + endpoint, {...options, cache: 'no-store'}); }
  catch {
    connection(false);
    throw new Error('Connection lost. Check the local FerroDB server and retry.');
  }
  const raw = await response.text();
  let data;
  try {
    //Keep integer cells and B+ tree keys exact when they exceed Number's 53-bit range.
    const precise = /-?\d{16}/.test(raw) ? raw.replace(/"(?:[^"\\]|\\.)*"|-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?/g, token =>
      /^-?\d{16,}$/.test(token) && !Number.isSafeInteger(Number(token)) ? '"' + token + '"' : token) : raw;
    data = JSON.parse(precise);
  }
  catch { throw new Error(raw.slice(0, 250) || 'Invalid server response'); }
  if (!response.ok) throw new Error(data.error || response.statusText);
  return data;
}
function connection(online) {
  $('connection').textContent = online ? 'Connected' : 'Offline';
  $('connection').className = 'connection ' + (online ? 'online' : 'offline');
}

//The textarea handles selection, IME and accessibility. The layer beneath it only paints tokens.
const token = /--[^\n]*|\/\*[\s\S]*?(?:\*\/|$)|'(?:[^']|'')*'?|\b(?:CREATE|DROP|TABLES?|INDEX|SHOW|DESCRIBE|EXPLAIN|ANALYZE|BEGIN|TRANSACTION|COMMIT|ROLLBACK|CHECKPOINT|INT|PRIMARY|KEY|TEXT|FLOAT|INSERT|INTO|VALUES|SELECT|FROM|WHERE|AND|OR|NOT|IS|NULL|AS|INNER|LEFT|OUTER|JOIN|ON|GROUP|HAVING|COUNT|SUM|AVG|MIN|MAX|ORDER|BY|ASC|DESC|LIMIT|OFFSET|DISTINCT|WITH|CASE|WHEN|THEN|ELSE|END|LIKE|IN|BETWEEN|ALTER|ADD|COLUMN|RENAME|TO|DEFAULT|UNIQUE|CHECK|FOREIGN|REFERENCES|VACUUM|UPDATE|SET|DELETE)\b|\b\d+(?:\.\d+)?\b/gi;
let line = 0;
function position() {
  const before = sql.value.slice(0, sql.selectionDirection === 'backward' ? sql.selectionStart : sql.selectionEnd);
  const lines = before.split('\n');
  $('position').textContent = 'Ln ' + lines.length + ', Col ' + (lines.at(-1).length + 1);
  if (line !== lines.length) {
    $('gutter').children[line - 1]?.classList.remove('here');
    line = lines.length;
    $('gutter').children[line - 1]?.classList.add('here');
  }
  scrollEditor();
}
function scrollEditor() {
  $('gutter').scrollTop = sql.scrollTop;
  const pre = $('highlight');
  pre.style.height = sql.clientHeight + 'px';
  pre.style.width = sql.clientWidth + 'px';
  pre.scrollLeft = sql.scrollLeft;
  pre.scrollTop = sql.scrollTop;
  $('current-line').style.top = 12 + (line - 1) * parseFloat(getComputedStyle(sql).lineHeight) - sql.scrollTop + 'px';
}
function paint() {
  const text = sql.value;
  const pre = document.createDocumentFragment();
  let cursor = 0;
  for (const match of text.matchAll(token)) {
    const str = match[0];
    const cls = str.startsWith('--') || str.startsWith('/*') ? 'comment' : str[0] === "'" ? 'lit' : /\d/.test(str[0]) ? 'num' : 'kw';
    pre.append(text.slice(cursor, match.index), element('span', cls, str));
    cursor = match.index + str.length;
  }
  pre.append(text.slice(cursor) + '\n');
  $('highlight').replaceChildren(pre);
  const gutter = $('gutter');
  const n = text.split('\n').length;
  while (gutter.childElementCount < n) gutter.append(element('div', '', gutter.childElementCount + 1));
  while (gutter.childElementCount > n) gutter.lastChild.remove();
  position();
}
sql.oninput = paint;
sql.onscroll = scrollEditor;
document.addEventListener('selectionchange', () => {
  if (document.activeElement === sql) position();
});
new ResizeObserver(scrollEditor).observe(sql);
document.addEventListener('keydown', event => {
  if ((event.ctrlKey || event.metaKey) && event.key === 'Enter' && !event.isComposing) {
    event.preventDefault();
    run(event.altKey ? 'analyze' : event.shiftKey);
  }
});

let serial = 1, docId = 1;
let docs = new Map([[docId, {text: sql.value}]]);
function setSql(text, focus = true) {
  sql.value = text;
  sql.scrollTop = sql.scrollLeft = 0;
  sql.setSelectionRange(text.length, text.length);
  if (focus) sql.focus();
  paint();
}
function drawDocs() {
  $('documents').replaceChildren();
  for (const id of docs.keys()) {
    const tab = element('div', 'doc' + (id === docId ? ' open' : ''));
    tab.append(button('Query ' + id + '.sql', 'document', () => switchDoc(id)));
    if (docs.size > 1) tab.append(button('Close query ' + id, 'close', () => {
      docs.delete(id);
      if (id === docId) switchDoc(Array.from(docs.keys()).at(-1));
      else drawDocs();
    }, 'icon-button'));
    $('documents').append(tab);
  }
  $('documents').querySelector('.open')?.scrollIntoView({block: 'nearest', inline: 'nearest'});
}
function saveDoc() {
  if (docs.has(docId)) {
    Object.assign(docs.get(docId), {
      text: sql.value, results, failure, index: results.indexOf(result), view,
      filter: $('find').value, page, table: current, selectedIndex
    });
  }
}
function switchDoc(id) {
  if (id === docId) return;
  saveDoc();
  docId = id;
  const doc = docs.get(id);
  setSql(doc.text);
  drawDocs();
  restoreOutput(doc);
}
function newDoc(query) {
  docs.set(++serial, {text: query, table: current});
  switchDoc(serial);
}
$('new').onclick = () => newDoc('');
function indexTemplate(table) {
  if (!table) return 'CREATE INDEX idx_items_price ON items (price);';
  const columns = table.columns.filter(col => !col.primary);
  const column = columns.find(col => !table.indexes.some(idx => idx.columns[0] === col.name)) || columns[0] || table.columns[0];
  const names = new Set(tables.flatMap(t => t.indexes.map(idx => idx.name.toLowerCase())));
  const base = 'idx_' + table.name + '_' + column.name;
  let name = base;
  for (let suffix = 2; names.has(name.toLowerCase()); suffix++) name = base + '_' + suffix;
  return 'CREATE INDEX ' + name + ' ON ' + table.name + ' (' + column.name + ');';
}
async function useTemplate(kind) {
  const table = tableByName(current);
  let key;
  if (kind === 'insert' && table) {
    const target = docId;
    try { key = (await api('next-key?table=' + encodeURIComponent(table.name))).key; }
    catch (err) { return notify(err.message, true); }
    if (target !== docId || current !== table.name) return;
  }
  const values = table?.columns.map(col => String(col.kind).toUpperCase() === 'TEXT' ? "'text'" : col.primary ? key : 0);
  const templates = {
    cte: "WITH paid AS (SELECT customer_id, amount FROM orders WHERE status = 'Paid')\nSELECT DISTINCT customer_id, CASE WHEN amount >= 100 THEN 'Large' ELSE 'Small' END AS size\nFROM paid ORDER BY customer_id, size LIMIT 20 OFFSET 0;",
    constraints: "CREATE TABLE invoices (id INT PRIMARY KEY, ref TEXT UNIQUE, amount FLOAT DEFAULT 0 CHECK (amount >= 0), customer_id INT REFERENCES customers(id));",
    alter: "ALTER TABLE " + (table?.name || "items") + " ADD COLUMN notes TEXT DEFAULT '';",
    vacuum: 'VACUUM;',
    select: table ? previewSql(table.name) : 'SELECT * FROM items LIMIT 100;',
    join: 'SELECT o.id, c.name, o.amount, o.status\nFROM orders o\nINNER JOIN customers c ON c.id = o.customer_id\nORDER BY o.id;',
    group: 'SELECT c.id, c.name, COUNT(o.id) AS orders, SUM(o.amount) AS revenue\nFROM customers c LEFT JOIN orders o ON c.id = o.customer_id\nGROUP BY c.id, c.name\nHAVING COUNT(o.id) >= 1\nORDER BY revenue DESC, c.id;',
    index: indexTemplate(table),
    analyze: "EXPLAIN ANALYZE\nSELECT id, amount FROM orders\nWHERE status = 'Paid' AND amount >= 100\nORDER BY amount DESC;",
    create: 'CREATE TABLE items (\n    id INT PRIMARY KEY,\n    name TEXT,\n    price FLOAT\n);',
    insert: table ? 'INSERT INTO ' + table.name + '\nVALUES (' + values.join(', ') + ');' : "INSERT INTO items VALUES (1, 'Notebook', 8.50);",
    describe: 'DESCRIBE ' + (current || 'items') + ';',
    show: 'SHOW TABLES;'
  };
  if (sql.value.trim() && sql.value.trim() !== 'SHOW TABLES;') newDoc(templates[kind]);
  else setSql(templates[kind]);
}
all('[data-sql]').forEach(item => item.onclick = () => useTemplate(item.dataset.sql));
drawDocs();
paint();
function showHistory(open) {
  $('history-toggle').setAttribute('aria-expanded', String(open));
  $('history').hidden = !open;
  if (!open) return;
  const list = $('entries');
  list.replaceChildren();
  if (!recent.length) list.append(element('div', 'no-objects', 'Successful queries will appear here.'));
  for (const entry of recent) {
    const item = button('', null, () => {
      if (sql.value.trim()) newDoc(entry.sql);
      else setSql(entry.sql);
      showHistory(false);
    });
    item.title = entry.sql;
    item.append(element('pre', '', entry.sql.replace(/\s+/g, ' ')), element('small', '', new Date(entry.when).toLocaleString()));
    list.append(item);
  }
}
$('history-toggle').onclick = () => showHistory($('history').hidden);
$('clear').onclick = () => {
  recent = [];
  saveLocal('queries.' + dbPath, recent);
  showHistory(true);
};
function remember(statement) {
  if (statement.length > 50000) return;
  recent = [{sql: statement, when: Date.now()}, ...recent.filter(e => e.sql !== statement)].slice(0, 50);
  saveLocal('queries.' + dbPath, recent);
}

//Schema and query lifecycle
const expanded = new Set();
const foldedIndexes = new Set();
function indexesOf(table) {
  if (!table) return [];
  const key = table.columns.find(c => c.primary);
  return [{name: '', columns: [key.name]}, ...table.indexes];
}
function selectTable(name, index = name === current ? selectedIndex : '') {
  current = name || '';
  const table = tableByName(current);
  $('table-select').value = current;
  const select = $('index-select');
  const indexes = indexesOf(table);
  selectedIndex = indexes.find(i => i.name === index)?.name || '';
  select.replaceChildren(...indexes.map(i => new Option((i.name || 'PRIMARY') + ' (' + i.columns.join(', ') + ')', i.name)));
  select.value = selectedIndex;
  select.title = select.selectedOptions[0]?.text || '';
  select.disabled = !table;
  $('locate-key').placeholder = selectedIndex ? 'Key text or page (P12)' : 'Key or page (P12)';
  $('order').textContent = 'B+ tree order ' + (table?.order ?? defaultOrder);
  drawTables();
}
function indexList(table) {
  const list = element('details', 'indexes');
  const indexes = indexesOf(table);
  const heading = element('summary', '', 'Indexes');
  heading.append(element('span', 'count', indexes.length));
  list.append(heading);
  list.open = !foldedIndexes.has(table.name);
  list.ontoggle = () => {
    if (list.open) foldedIndexes.delete(table.name);
    else foldedIndexes.add(table.name);
  };
  for (const index of indexes) {
    const item = button('', 'tree', () => {
      selectTable(table.name, index.name);
      if (mobile.matches) document.body.classList.add('collapsed');
      tab('tree');
    }, 'index-entry');
    const name = index.name ? (index.unique ? 'UNIQUE · ' : '') + index.name : 'PRIMARY';
    const columns = '(' + index.columns.join(', ') + ')';
    const text = element('span', '', name);
    text.append(element('small', '', columns));
    item.append(text);
    item.title = name + ' ' + columns + ' · Inspect B+ tree';
    item.setAttribute('aria-pressed', String(table.name === current && index.name === selectedIndex));
    list.append(item);
  }
  return list;
}
function drawTables() {
  const list = $('tables');
  list.replaceChildren();
  const filter = $('filter').value.trim().toLowerCase();
  $('table-count').textContent = number(tables.length);
  for (const table of tables) {
    const name = table.name;
    if (!name.toLowerCase().includes(filter)) continue;
    const row = element('div', 'table-row' + (name === current ? ' active' : ''));
    const open = expanded.has(name);
    const toggle = button((open ? 'Collapse ' : 'Expand ') + name, open ? 'down' : 'right', () => {
      if (open) expanded.delete(name);
      else expanded.add(name);
      drawTables();
    }, 'icon-button expand');
    toggle.setAttribute('aria-expanded', String(open));
    const preview = button('', 'table', () => {
      if (running) return;
      expanded.add(name);
      selectTable(name);
      if (mobile.matches) document.body.classList.add('collapsed');
      const query = previewSql(name);
      if (sql.value.trim() && sql.value.trim() !== 'SHOW TABLES;' && sql.value !== query) newDoc(query);
      else setSql(query, false);
      run();
    }, 'preview');
    preview.title = name + ' · ' + plural(table.rows, 'row') + ' · Preview data';
    preview.append(element('span', 'table-name', name), element('span', 'count', number(table.rows)));
    row.append(toggle, preview);
    list.append(row);
    if (!open) continue;
    const columns = element('div', 'columns');
    for (const {name, kind, primary, not_null} of table.columns) {
      const entry = element('div', 'column-row');
      entry.title = name + ' ' + kind + (primary ? ' PRIMARY KEY' : not_null ? ' NOT NULL' : ' NULL');
      const def = table.defaults?.[name.toLowerCase()];
      if (def !== undefined) entry.title += ' DEFAULT ' + JSON.stringify(def);
      for (const key of table.foreign_keys || []) {
        if (key.columns.some(n => n.toLowerCase() === name.toLowerCase())) {
          entry.title += ' REFERENCES ' + key.parent + ' (' + key.targets.join(', ') + ')';
        }
      }
      entry.append(icon(primary ? 'key' : 'column'), element('span', '', name), element('span', 'kind', kind + (!primary && not_null ? ' NN' : '')));
      columns.append(entry);
    }
    if (table.checks) columns.append(element('div','column-row', plural(table.checks,'CHECK constraint')));
    columns.append(indexList(table));
    list.append(columns);
  }
  if (!list.children.length) {
    const help = element('div', 'no-objects', filter ? 'No matching tables.' : 'This database has no tables.');
    if (!filter) help.append(element('br'), button('Create table', 'plus', () => {
      if (mobile.matches) document.body.classList.add('collapsed');
      useTemplate('create');
    }));
    list.append(help);
  }
}
$('filter').oninput = drawTables;
async function status(preferred, refreshTree = true) {
  const token = sessionVersion;
  const info = await api('status');
  if (token !== sessionVersion) return;
  const filename = info.path.split(/[\\/]/).at(-1);
  connection(true);
  $('path').textContent = info.display_path || info.path;
  $('path').title = info.path;
  $('file-size').textContent = info.size >= 1048576 ? number(info.size / 1048576) + ' MiB' : number(info.size / 1024) + ' KiB';
  defaultOrder = info.order;
  $('work-mem').textContent = 'Workspace ' + number(info.work_mem / 1024) + ' KiB';
  $('dbname').textContent = filename;
  document.title = filename + ' · FerroDB';
  const first = dbPath !== info.path;
  if (first) {
    dbPath = info.path;
    recent = readLocal('queries.' + dbPath, []);
    if (!Array.isArray(recent)) recent = [];
  }
  tables = info.tables;
  const probe = $('probe-table');
  const before = probe.value;
  probe.replaceChildren(...tables.map(t => new Option(t.name, t.name)));
  probe.value = tableByName(before)?.name || tableByName('orders')?.name || tables[0]?.name || '';
  $('probe-result').replaceChildren();
  $('probe-go').disabled = !tables.length;
  const selected = tableByName(preferred || current) || tables[0];
  $('table-select').replaceChildren(...tables.map(t => new Option(t.name, t.name)));
  if (selected && (first || preferred)) expanded.add(selected.name);
  selectTable(selected?.name);
  if (first && selected && sql.value === 'SHOW TABLES;') setSql(previewSql(selected.name), false);
  if (refreshTree && view === 'tree') loadTree();
  if (view === 'distribution') distribution();
}
$('refresh').onclick = async () => {
  try {
    await status();
    if (!result && !failure) drawGrid();
    notify('Schema refreshed');
  } catch (err) { notify(err.message, true); }
};
function tab(id) {
  view = id;
  for (const button of all('[data-tab]')) {
    const active = button.dataset.tab === id;
    button.setAttribute('aria-selected', String(active));
    $(button.dataset.tab).hidden = !active;
    if (active) button.scrollIntoView({block: 'nearest', inline: 'nearest'});
  }
  if (id === 'tree') loadTree();
  if (id === 'distribution') distribution();
  if (id === 'page') inspectPage(inspected);
  if (id === 'wal') readWal();
  if (id === 'buffer') {
    if (lastPool) renderBuffer(lastPool);
    poll();
  }
}
all('[data-tab]').forEach(item => item.onclick = () => tab(item.dataset.tab));
$('monitor').onclick = () => {
  if (mobile.matches) document.body.classList.add('collapsed');
  tab('buffer');
};
function busy(value) {
  running = value;
  for (const slot of all('[data-session]')) slot.disabled = value;
  for (const id of ['run','explain','analyze','sample','refresh']) $(id).disabled = value;
  updateControls();
}
async function run(explain = false, sample = false) {
  if (running) return;
  const selected = sql.value.slice(sql.selectionStart, sql.selectionEnd).trim();
  let statement = selected || sql.value.trim();
  if (sample) {
    statement = 'SELECT *\nFROM orders\nORDER BY id;';
    if (sql.value.trim() && sql.value.trim() !== 'SHOW TABLES;' && sql.value !== statement) newDoc(statement);
    else setSql(statement, false);
    $('filter').value = '';
  }
  if (!statement) return notify('Enter a SQL statement first.', true);
  //Explain exactly one SELECT, ignoring semicolons in strings and comments.
  if (explain) {
    const structure = statement.replace(/--[^\n]*|\/\*[\s\S]*?\*\/|'(?:[^']|'')*'/g, token =>
      token.startsWith("'") ? "''" : ' ').trim().replace(/;$/, '');
    if (!/^(?:EXPLAIN\s+(?:ANALYZE\s+)?)?SELECT\b/i.test(structure) || structure.includes(';')) {
      return notify('Highlight one SELECT statement to explain.', true);
    }
    if (!/^EXPLAIN\b/i.test(structure)) {
      statement = (explain === 'analyze' ? 'EXPLAIN ANALYZE ' : 'EXPLAIN ') + statement;
    } else if (explain === 'analyze' && !/^EXPLAIN\s+ANALYZE\b/i.test(structure)) {
      statement = statement.replace(/^((?:\s|--[^\n]*|\/\*[\s\S]*?\*\/)*)EXPLAIN\b/i, '$1EXPLAIN ANALYZE');
    }
  }
  //Bind the response to the document that initiated the request, even if focus changes.
  const target = docs.get(docId);
  const previous = view;
  busy(true);
  activity(sample ? 'Loading sample…' : 'Running…', 'history');
  let output, error;
  try {
    output = (await api(sample ? 'sample' : 'query', sample ? {} : {sql: statement})).results;
    if (!output.length) throw new Error('No SQL statement returned a result.');
    remember(statement);
  } catch (err) {
    output = [];
    error = err.message;
  }
  const last = output.at(-1);
  const plan = last?.kind === 'explain' || last?.kind === 'analyze';
  const next = plan ? 'plan' : previous === 'distribution' && last?.plan === 'ANALYZE' ? 'distribution' : previous === 'tree' && last?.table && !sample ? 'tree' : 'grid';
  //Refresh even after failure. An earlier implicit statement could have committed.
  try { await status(target === docs.get(docId) ? last?.table : current, target !== docs.get(docId)); }
  catch (err) { notify('Schema refresh failed. ' + err.message, true); }
  Object.assign(target, {results: output, failure: error, index: output.length - 1, view: next,
    table: last?.table, selectedIndex, filter: '', page: 0});
  await readWal();
  busy(false);
  if (target === docs.get(docId)) {
    restoreOutput(target);
    if (next === 'tree' && last.kind === 'command') notify('Query completed · ' + plural(last.affected, 'row') + ' affected');
  }
  poll();
}
$('run').onclick = () => run();
$('explain').onclick = () => run(true);
$('analyze').onclick = () => run('analyze');
$('sample').onclick = () => run(false, true);

function restoreOutput(doc) {
  results = doc.results || [];
  failure = doc.failure;
  if (doc.table && tableByName(doc.table)) selectTable(tableByName(doc.table).name, doc.selectedIndex);
  $('result-select').replaceChildren(...results.map((r,i) => new Option('Result ' + (i + 1) + ' · ' + r.plan, i)));
  if (results.length) {
    chooseResult(doc.index, doc);
  } else {
    result = null;
    $('stats').replaceChildren();
    activity(failure ? 'Query failed' : 'Ready', failure ? 'error' : 'check');
    drawGrid();
    drawPlan();
  }
  tab(doc.view || 'grid');
}

function badge(plan) {
  return element('span', 'badge' + (plan.endsWith('INDEX_SCAN') ? ' index' : ''), plan);
}
function chooseResult(index, saved) {
  result = results[index];
  $('result-select').value = index;
  if (result.table && tableByName(result.table)) selectTable(tableByName(result.table).name);
  $('find').value = saved?.filter || '';
  filterRows(saved?.page || 0);
  activity('Success');
  const count = result.kind === 'analyze' ? result.operator?.actual_rows : result.rows.length;
  $('stats').replaceChildren(
    badge(result.plan), element('span', '', micros(result.elapsed_ms === undefined ? result.elapsed_us : result.elapsed_ms * 1000)),
    element('span', '', result.kind === 'explain' ? 'Plan only' : plural(count ?? result.rows.length, 'row')), element('span', '', number(result.affected) + ' affected'),
    element('span', '', number(result.scanned_rows) + ' scanned'), element('span', '', plural(result.page_reads, 'page read')),
    ...(result.spill_files ? [element('span', '', number(result.spill_bytes / 1024) + ' KiB spilled · ' + plural(result.spill_files, 'file'))] : [])
  );
  drawGrid();
  drawPlan();
}
$('result-select').onchange = () => chooseResult(Number($('result-select').value));

function attachResizer(th, grid) {
  const handle = element('span', 'resize-column');
  handle.title = 'Drag to resize column';
  let start;
  handle.onpointerdown = event => {
    event.preventDefault();
    handle.setPointerCapture(event.pointerId);
    const headers = Array.from(th.parentElement.cells);
    const widths = headers.map(cell => cell.getBoundingClientRect().width);
    headers.forEach((cell,i) => cell.style.width = widths[i] + 'px');
    start = {x:event.clientX, column:th.offsetWidth, width:grid.offsetWidth};
    grid.style.minWidth = '0';
    grid.style.width = start.width + 'px';
  };
  handle.onpointermove = event => {
    if (!handle.hasPointerCapture(event.pointerId)) return;
    const width = Math.max(64, start.column + event.clientX - start.x);
    th.style.width = width + 'px';
    grid.classList.add('resized');
    grid.style.width = (start.width + width - start.column) + 'px';
  };
  th.append(handle);
}
const pageSize = 100;
function drawGrid() {
  const body = $('grid-body');
  $('grid-tools').hidden = !result || (!result.columns.length && results.length < 2);
  if (failure) return empty(body, 'error', 'Query failed', failure);
  if (!result && !tables.length) return empty(body, 'db', 'Your database is ready',
    'Load three sample tables or start with your own schema.',
    button('Load sample tables', 'sample', () => run(false, true), 'primary'),
    button('Create table', 'plus', () => useTemplate('create')));
  if (!result) return empty(body, 'table', 'No results yet', 'Run a query with Ctrl+Enter or select a table in the explorer.');
  const {columns, rows, table, affected} = result;
  $('result-select').hidden = results.length < 2;
  $('result-title').textContent = results.length > 1 ? '' : table || 'Results';
  if (!columns.length && results.length === 1) return empty(body, 'check', 'Statement completed', plural(affected, 'row') + ' affected.');
  const first = page * pageSize;
  const end = Math.min(filtered.length, first + pageSize);
  $('pages').textContent = (filtered.length ? number(first + 1) + '–' + number(end) : '0') + ' of ' + number(filtered.length);
  $('prev').disabled = first === 0;
  $('next').disabled = end === filtered.length;
  $('copy').disabled = !filtered.length;
  if (!columns.length) return empty(body, 'check', 'Statement completed', plural(affected, 'row') + ' affected.');
  const grid = element('table');
  const head = grid.createTHead().insertRow();
  head.append(element('th', '', '#'));
  const schema = table && tableByName(table);
  const numeric = columns.map((name, i) => {
    const column = schema?.columns?.find(c => c.name === name);
    const isNum = column ? column.kind !== 'TEXT' : typeof rows.find(row => row[i] != null)?.[i] === 'number';
    const th = element('th', isNum ? 'numeric' : '');
    if (column?.primary) th.append(icon('key'), ' ');
    th.append(name);
    th.title = name + (column ? ' · ' + column.kind : '');
    attachResizer(th, grid);
    head.append(th);
    return isNum;
  });
  grid.style.width = (49 + columns.length * 140) + 'px';
  const tbody = grid.createTBody();
  for (let i = first; i < end; i++) {
    const row = tbody.insertRow();
    row.insertCell().textContent = i + 1;
    for (const [j, value] of filtered[i].entries()) {
      const cell = row.insertCell();
      cell.textContent = cell.title = value === null ? 'NULL' : String(value);
      cell.tabIndex = 0;
      if (numeric[j]) cell.className = 'numeric';
      if (value === null) cell.classList.add('sql-null');
    }
  }
  tbody.onclick = event => {
    tbody.querySelector('.chosen')?.classList.remove('chosen');
    event.target.closest('tr')?.classList.add('chosen');
  };
  body.replaceChildren(grid);
  if (!filtered.length) body.append(element('p', 'no-objects', filteredText ? 'No matching rows.' : 'No rows returned.'));
  body.scrollTop = 0;
}
$('prev').onclick = () => { page--; drawGrid(); };
$('next').onclick = () => { page++; drawGrid(); };
function filterRows(number) {
  filteredText = $('find').value.toLowerCase();
  filtered = filteredText ? result.rows.filter(row => row.some(value => String(value).toLowerCase().includes(filteredText))) : result.rows;
  page = number;
}
$('find').oninput = () => {
  filterRows(0);
  drawGrid();
};
$('copy').onclick = async () => {
  const tsv = [result.columns,...filtered].map(row => row.map(value => {
    const text = value === null ? 'NULL' : String(value);
    return /[\t\n\r"]/.test(text) ? '"' + text.replaceAll('"','""') + '"' : text;
  }).join('\t')).join('\n');
  try {
    await navigator.clipboard.writeText(tsv);
    notify('Copied ' + plural(filtered.length, 'row'));
  } catch { notify('Clipboard access is unavailable.', true); }
};
function metrics(values) {
  const container = element('div', 'metrics');
  for (const [label, value] of values) {
    const field = element('div', 'metric');
    field.append(element('span', '', label), element('strong', '', value));
    container.append(field);
  }
  return container;
}
function drawPlan() {
  const pane = $('plan');
  if (!result) return empty(pane, 'flow', 'No execution plan', 'Run a query or choose Explain to see the scan method and estimated cost.');
  const analyze = result.kind === 'analyze';
  const explain = result.kind === 'explain';
  const trace = element('div', 'trace');
  trace.append(icon('db'), element('span', 'plan-name', result.table || 'Catalog'), icon('arrow'), badge(result.plan));
  const method = result.plan === 'INDEX_SCAN' ? 'Primary key lookup or range scan' :
    result.plan === 'SECONDARY_INDEX_SCAN' ? 'Secondary index scan → primary key lookup' :
    result.plan === 'SEQ_SCAN' ? 'Sequential scan of table rows' :
    result.operator ? 'Physical operators · inclusive timings' : 'Direct operation';
  trace.append(element('span', 'muted', method), element('span', 'push'));
  if (explain || result.kind === 'query') trace.append(button('Explain Analyze', 'run', () => run('analyze')));
  if (analyze) trace.append(element('span', 'badge index', 'ANALYZE'));
  const measured = n => explain || n == null ? '—' : number(n);
  pane.replaceChildren(trace, metrics([
    ['Estimated cost', number(result.estimated_cost)], ['Rows scanned', measured(result.scanned_rows)],
    ['Page reads', measured(result.page_reads)], [explain ? 'Planning' : 'Elapsed', micros(result.elapsed_ms * 1000)]
  ]));
  if (result.spill_files) pane.append(metrics([['Spill files', number(result.spill_files)], ['Bytes written',number(result.spill_bytes)]]));
  const grid = element('table');
  const body = grid.createTBody();
  if (result.operator) {
    grid.className = 'operators';
    const head = grid.createTHead().insertRow();
    for (const name of ['Operator', 'Est. rows', 'Actual rows', 'Page visits', 'Elapsed']) head.append(element('th','',name));
    function render(op, prefix = '', branch = '') {
      const row = body.insertRow();
      const cell = row.insertCell();
      const label = element('span', 'operator-label');
      if (branch) label.append(element('span', 'branch-guide', prefix + branch));
      const name = op.name === 'SECONDARY_INDEX_SCAN' ? 'SecondaryIndexScan' : op.name;
      const text = element('span', '', name);
      if (['HashJoin', 'NestedLoopJoin', 'Aggregate', 'SecondaryIndexScan'].includes(name)) text.className = 'physical';
      if (op.details) text.append(element('small', '', op.details));
      label.append(text);
      cell.append(label);
      row.insertCell().textContent = number(op.estimated_rows);
      row.insertCell().textContent = measured(op.actual_rows);
      row.insertCell().textContent = measured(op.pages);
      row.insertCell().textContent = explain || op.elapsed_us == null ? '—' : micros(op.elapsed_us);
      const indent = prefix + (branch === '├─ ' ? '│  ' : branch ? '   ' : '');
      op.children.forEach((child,i) => render(child, indent, i === op.children.length - 1 ? '└─ ' : '├─ '));
    }
    render(result.operator);
  } else {
    const details = (explain || analyze) && result.rows.length === 1
      ? result.columns.map((c,i) => [c, result.rows[0][i]])
      : [['Output', plural(result.rows.length, 'row')], ['Columns', result.columns.join(', ') || '—']];
    for (const [label,value] of details) {
      const row = body.insertRow();
      row.insertCell().textContent = label;
      row.insertCell().textContent = value;
    }
  }
  pane.append(grid);
}


//Lay out child subtrees before centering each parent above its descendants.
let graph, treeVersion = 0, panning, pendingFrame;
let tx = 0, ty = 0, zoom = 1, fitted = true;
let graphTable, graphIndex, located, visited = new Set(), previousPage = new Map();
function layout(data, secondary) {
  const nodes = new Map();
  const gap = secondary ? 23 : 38;
  const measure = document.createElement('canvas').getContext('2d');
  measure.font = '12px ' + getComputedStyle(document.documentElement).getPropertyValue('--mono');
  //Stack long tuples in columns. Align leaf centers to keep sibling links horizontal.
  const heights = data.levels.map(level => secondary ?
    Math.min(10, level.reduce((n, p) => Math.max(n, p.keys.length), 1)) * 23 + 8 : 32);
  const centers = [];
  let height = 0;
  for (const h of heights) {
    centers.push(height + 22 + h / 2);
    height += h + (secondary ? 56 : 74);
  }
  for (let depth = data.levels.length - 1; depth >= 0; depth--) {
    for (const page of data.levels[depth]) {
      const cells = page.keys.length ? page.keys.map(String) : ['∅'];
      const labels = cells.map(key => key.length > 42 ? key.slice(0,26) + '…' + key.slice(-14) : key);
      const perColumn = secondary ? Math.min(10, cells.length) : 1;
      const widths = [];
      for (let i = 0; i < cells.length; i += perColumn) {
        const block = labels.slice(i, i + perColumn);
        widths.push(secondary ? Math.ceil(Math.max(...block.map(s => measure.measureText(s).width))) + 18 :
          Math.max(30, block[0].length * 7.5 + 16));
      }
      const width = Math.max(52, widths.reduce((a,b) => a + b, 0));
      if (widths.length === 1) widths[0] = width;
      const children = page.children.map(id => nodes.get(id));
      const childWidth = children.reduce((sum, c) => sum + c.span + gap, -gap);
      const h = secondary ? perColumn * 23 + 8 : 32;
      nodes.set(page.id, {...page, cells, labels, widths, perColumn, children, width, height: h, childWidth,
        span: Math.max(width, childWidth), y: centers[depth] - h / 2});
    }
  }
  function place(node, x) {
    node.x = x;
    let left = x - node.childWidth / 2;
    for (const child of node.children) {
      place(child, left + child.span / 2);
      left += child.span + gap;
    }
  }
  const root = nodes.get(data.root);
  place(root, root.span / 2);
  return {nodes, width: root.span, height: centers.at(-1) + heights.at(-1)/2 + 2};
}
function drawGraph() {
  if (!graph || view !== 'tree') return;
  const host = $('canvas');
  const w = host.clientWidth, h = host.clientHeight;
  const links = document.createDocumentFragment();
  const highlights = document.createDocumentFragment();
  const shapes = document.createDocumentFragment();
  const showText = zoom > .12 || graph.nodes.size < 1200;
  for (const node of graph.nodes.values()) {
    const {x,y,width,height,labels,widths,perColumn} = node;
    const left = x - width / 2, right = left + width;
    const center = y + height / 2;
    if (tx + zoom * (x + node.span / 2 + 40) < 0 || tx + zoom * (x - node.span / 2 - 40) > w) continue;
    if (ty + zoom * (node.children[0]?.y ?? y + height) < 0 || ty + zoom * (y - 22) > h) continue;
    for (const child of node.children) {
      const hit = previousPage.get(child.id) === node.id;
      (hit ? highlights : links).append(vector('path', {class: hit ? 'visited' : '', d: 'M' + x + ' ' + (y+height) + 'V' + (y+height+19) + 'H' + child.x + 'V' + (child.y-19)}));
    }
    if (node.next != null) {
      const target = graph.nodes.get(node.next);
      if (target) {
        const hit = previousPage.get(target.id) === node.id;
        links.append(vector('path', {class: hit ? 'link visited' : 'link', d: 'M' + (right+2) + ' ' + center + 'H' + (target.x-target.width/2-3)}));
      }
    }
    if (tx + zoom * right < 0 || tx + zoom * left > w) continue;
    const g = vector('g', {'data-page': node.id, role:'button', tabindex:0, 'aria-label':'Inspect page ' + node.id});
    if (visited.has(node.id)) g.classList.add('visited');
    if (node.id === located) g.classList.add('located');
    g.append(vector('title', {}, 'Page ' + node.id + ' · ' + node.cells.join(', ')),
      vector('rect', {x: left, y, width, height, rx: 5, class: node.leaf ? 'leaf' : 'internal'}));
    if (showText) {
      g.append(vector('text', {x, y: y-7, class:'page'}, 'P' + node.id));
      let edge = left;
      for (let j = 0; j < widths.length; j++) {
        if (j) g.append(vector('line',{x1:edge,x2:edge,y1:y,y2:y+height}));
        for (let k = 0; k < perColumn && j*perColumn+k < labels.length; k++) {
          const baseline = perColumn === 1 ? center+4 : y+20+k*23;
          if (k) g.append(vector('line',{x1:edge,x2:edge+widths[j],y1:baseline-16,y2:baseline-16}));
          g.append(vector('text', {x:edge+widths[j]/2, y:baseline}, labels[j*perColumn+k]));
        }
        edge += widths[j];
      }
    }
    shapes.append(g);
  }
  $('topology').setAttribute('transform', 'translate(' + tx + ' ' + ty + ') scale(' + zoom + ')');
  $('topology').replaceChildren(links, highlights, shapes);
  $('zoom').textContent = number(+(zoom * 100).toFixed(1)) + '%';
}
function redraw() {
  cancelAnimationFrame(pendingFrame);
  pendingFrame = requestAnimationFrame(drawGraph);
}
function fitTree() {
  if (!graph || view !== 'tree') return;
  const w = $('canvas').clientWidth, h = $('canvas').clientHeight;
  zoom = Math.max(.00001, Math.min(1.3, (w-38)/graph.width, (h-36)/graph.height));
  tx = (w - graph.width * zoom) / 2;
  ty = (h - graph.height * zoom) / 2;
  fitted = true;
  redraw();
}
async function loadTree() {
  const version = ++treeVersion;
  const name = current;
  const index = selectedIndex;
  $('tree-empty').replaceChildren();
  $('tree-info').textContent = '';
  const preserve = graphTable === name && graphIndex === index && graph;
  if (!preserve) {
    $('topology').replaceChildren();
    graph = located = null;
    $('locate-key').value = '';
  }
  $('visit-count').hidden = true;
  if (!name) return empty($('tree-empty'),'tree','No indexes yet','Create a table to inspect its primary key.');
  try {
    const data = await api('btree/' + encodeURIComponent(name) + (index ? '?index=' + encodeURIComponent(index) : ''));
    if (version !== treeVersion || view !== 'tree' || name !== current || index !== selectedIndex) return;
    graph = layout(data, !!index);
    graphTable = name;
    graphIndex = index;
    const trace = ['query','analyze'].includes(result?.kind);
    //The server emits first visits in order. Highlight consecutive tree pages only.
    const route = trace ? result.visited_pages.filter(id => graph.nodes.has(id)) : [];
    visited = new Set(route);
    previousPage = new Map(route.map((id,i) => [id,route[i-1]]));
    $('visit-count').textContent = plural(visited.size, 'page') + ' visited';
    $('visit-count').hidden = !visited.size;
    $('visit-count').title = 'First visits in query order · ' + route.slice(0,40).map(id => 'P' + id).join(' → ') + (route.length > 40 ? ' …' : '');
    $('tree-info').textContent = plural(data.levels.length,'level') + ' · ' + plural(graph.nodes.size,'page');
    if (preserve) {
      fitted = false;
      redraw();
    } else fitTree();
  } catch (err) {
    if (version !== treeVersion) return;
    graph = null;
    $('topology').replaceChildren();
    empty($('tree-empty'),'error','Cannot inspect tree',err.message);
  }
}
$('locate').onsubmit = event => {
  event.preventDefault();
  if (!graph) return;
  const input = $('locate-key').value.trim();
  const pageId = input.match(/^P(\d+)$/i);
  if (!pageId && !graphIndex && !/^[+-]?\d{1,19}$/.test(input)) return notify('Enter an integer key or a page ID such as P12.', true);
  const key = pageId ? null : graphIndex ? input.toLowerCase() : String(BigInt(input));
  const matches = text => graphIndex ? text.toLowerCase().includes(key) : text === key;
  const node = pageId ? graph.nodes.get(Number(pageId[1])) :
    Array.from(graph.nodes.values()).find(item => item.leaf && item.cells.some(matches));
  located = node?.id;
  if (!node) {
    redraw();
    return notify('No matching ' + (pageId ? 'page' : 'key') + ' in ' + current + '.', true);
  }
  let x = node.x;
  if (key !== null) {
    const i = Math.floor(node.cells.findIndex(matches) / node.perColumn);
    x += node.widths.slice(0,i).reduce((a,b) => a+b, 0) + (node.widths[i] - node.width)/2;
  }
  zoom = Math.max(zoom, 1.15);
  tx = $('canvas').clientWidth / 2 - x * zoom;
  ty = $('canvas').clientHeight / 2 - (node.y + node.height / 2) * zoom;
  fitted = false;
  redraw();
};
$('locate-key').oninput = () => { located = null; redraw(); };
function scale(factor, x = $('canvas').clientWidth/2, y = $('canvas').clientHeight/2) {
  if (!graph) return;
  const next = Math.max(.00001, Math.min(5, zoom * factor));
  tx = x - (x-tx) * next / zoom;
  ty = y - (y-ty) * next / zoom;
  zoom = next;
  fitted = false;
  redraw();
}
$('table-select').onchange = event => { selectTable(event.target.value); loadTree(); };
$('index-select').onchange = event => { selectTable(current, event.target.value); loadTree(); };
$('tree-refresh').onclick = loadTree;
$('zoom-in').onclick = () => scale(1.35);
$('zoom-out').onclick = () => scale(1/1.35);
$('fit').onclick = fitTree;
$('graph').onwheel = event => {
  event.preventDefault();
  const {left, top} = $('graph').getBoundingClientRect();
  scale(event.deltaY < 0 ? 1.15 : 1/1.15, event.clientX-left, event.clientY-top);
};
$('graph').onpointerdown = event => {
  if (event.button !== 0) return;
  $('graph').setPointerCapture(event.pointerId);
  panning = {x: event.clientX - tx, y: event.clientY - ty, id: event.target.closest('[data-page]')?.dataset.page};
};
$('graph').onpointermove = event => {
  if (!panning) return;
  if (!panning.dragged && Math.hypot(event.clientX-panning.x-tx, event.clientY-panning.y-ty) < 4) return;
  panning.dragged = true;
  tx = event.clientX - panning.x;
  ty = event.clientY - panning.y;
  fitted = false;
  redraw();
};
$('graph').onpointerup = () => {
  if (panning?.id && !panning.dragged) openPage(Number(panning.id));
  panning = null;
};
$('graph').onkeydown = event => {
  if (event.key === 'Enter' && event.target.dataset.page) openPage(Number(event.target.dataset.page));
};
$('graph').onlostpointercapture = () => panning = null;
new ResizeObserver(() => fitted ? fitTree() : redraw()).observe($('canvas'));

//Page inspection reads the newest page image without touching the LRU.
let inspected = 0, pageVersion = 0;
const hex = (n, size = 2) => n.toString(16).toUpperCase().padStart(size, '0');
function openPage(id) {
  inspected = id;
  tab('page');
}
$('page-form').onsubmit = event => {
  event.preventDefault();
  openPage($('page-id').valueAsNumber);
};
$('page-refresh').onclick = () => inspectPage(inspected);
$('page-prev').onclick = () => openPage(inspected - 1);
$('page-next').onclick = () => openPage(inspected + 1);
async function inspectPage(id) {
  const version = ++pageVersion;
  $('page-id').value = id;
  $('page-prev').disabled = !id;
  $('page-next').disabled = id === 4294967295;
  const host = $('page-body');
  $('page-kind').textContent = '';
  $('page-state').hidden = true;
  host.replaceChildren();
  try {
    const data = await api('page/' + id);
    if (version !== pageVersion) return;
    $('page-kind').textContent = data.kind;
    $('page-state').hidden = false;
    $('page-state').textContent = data.dirty ? 'Dirty' : 'Clean';
    $('page-state').className = 'badge ' + (data.dirty ? 'pending' : 'index');
    const stats = metrics([
      ['Page ID', 'P' + data.id], ['Entries', number(data.entries)], ['Next page', data.next ? 'P' + data.next : '—'],
      ['Used bytes', number(data.used)], ['Free bytes', number(data.free)], ['Page LSN', data.page_lsn ?? (data.dirty ? 'Pending' : 'Checkpointed')]
    ]);
    const legend = element('div','row byte-legend');
    for (const [kind, label] of Object.entries({header:'Header',key:'Key',length:'Length',data:'Payload',free:'Free'})) {
      legend.append(element('span', 'byte-' + kind, label));
    }
    host.append(stats, legend, hexDump(data));
    host.scrollTop = host.scrollLeft = 0;
  } catch (err) {
    if (version === pageVersion) empty(host,'error','Cannot inspect P' + id,err.message);
  }
}
function hexDump({bytes, fields}) {
  const layout = new Array(bytes.length);
  for (const field of fields) layout.fill(field, field.start, field.end);
  const dump = element('div', 'dump');
  const header = element('div', 'dump-line dump-head');
  const columns = Array.from({length:16}, (_,i) => hex(i)).join(' ');
  header.append(element('span','','Offset'), element('span','',columns), element('span','','ASCII'));
  dump.append(header);
  for (let offset = 0; offset < bytes.length; offset += 16) {
    const line = element('div', 'dump-line');
    const binary = element('span'), ascii = element('span');
    line.append(element('span','address','0x' + hex(offset,4)), binary, ascii);
    const end = Math.min(bytes.length, offset + 16);
    for (let i = offset; i < end;) {
      const field = layout[i];
      let j = i + 1;
      while (j < end && layout[j] === field) j++;
      const part = bytes.slice(i,j);
      const cls = 'byte-' + (field?.kind || 'data');
      const pair = [element('span',cls,part.map(b => hex(b)).join(' ')),
        element('span',cls,part.map(b => b >= 32 && b < 127 ? String.fromCharCode(b) : '·').join(''))];
      for (const span of pair) {
        span.title = (field?.label || 'Payload') + ' · 0x' + hex(field?.start ?? i, 4) + '–0x' + hex((field?.end ?? j)-1, 4);
        span.onmouseenter = () => pair.forEach(item => item.classList.add('marked'));
        span.onmouseleave = () => pair.forEach(item => item.classList.remove('marked'));
      }
      if (i > offset) binary.append(' ');
      binary.append(pair[0]);
      ascii.append(pair[1]);
      i = j;
    }
    dump.append(line);
  }
  return dump;
}

//A session owns its SQL tabs, output and read view. The server never
//receives the other session's transaction guard on an editor write.
for (const slot of all('[data-session]')) {
  slot.onclick = () => switchSession(slot.dataset.session);
}
async function switchSession(name) {
  if (running || name === sessionName) return;
  busy(true);
  saveDoc();
  const compare = view === 'wal';
  Object.assign(states[sessionName], {docs, docId, serial, inspected, wal});
  sessionName = name;
  sessionVersion++;
  treeVersion++;
  pageVersion++;
  poolVersion++;
  walVersion++;
  graph = graphTable = graphIndex = selectedFrame = lastPool = undefined;
  current = selectedIndex = '';
  inspected = states[name].inspected ?? 0;
  tables = [];
  wal = states[name].wal;
  $('probe-result').replaceChildren();
  $('filter').value = '';
  $('tx-indicator').lastElementChild.textContent = 'Connecting';
  for (const slot of all('[data-session]')) {
    slot.setAttribute('aria-pressed', String(slot.dataset.session === name));
  }
  docId = states[name].docId ?? 1;
  serial = states[name].serial ?? 1;
  docs = states[name].docs || new Map([[1, {text:'SHOW TABLES;'}]]);
  const doc = docs.get(docId);
  setSql(doc.text, false);
  drawDocs();
  try {
    await status(doc.table, false);
  } catch (err) {
    drawTables();
    notify(err.message, true);
  }
  restoreOutput(compare ? {...doc, view:'wal'} : doc);
  await readWal();
  busy(false);
  poll();
}

$('probe-table').onchange = $('probe-key').oninput = () => $('probe-result').replaceChildren();
$('probe-form').onsubmit = async event => {
  event.preventDefault();
  if (running) return;
  const table = $('probe-table').value, key = $('probe-key').value;
  const host = $('probe-result');
  const endpoint = 'probe?' + new URLSearchParams({table,key});
  busy(true);
  try {
    const rows = await Promise.all(['A','B'].map(async name => {
      try { return await api(endpoint, undefined, name); }
      catch (err) { return {error:err.message}; }
    }));
    if (table !== $('probe-table').value || key !== $('probe-key').value) return;
    const columns = [...new Set(rows.flatMap(r => r.columns || []))];
    const grid = element('table');
    const head = grid.createTHead().insertRow();
    for (const title of ['Session',...columns]) head.append(element('th','',title));
    const body = grid.createTBody();
    for (const [i, data] of rows.entries()) {
      const line = body.insertRow();
      line.insertCell().textContent = i ? 'B' : 'A';
      if (!data.row) {
        const cell = line.insertCell();
        cell.colSpan = columns.length || 1;
        cell.className = data.error ? 'error' : 'muted';
        cell.textContent = data.error || 'No visible row';
        continue;
      }
      for (const column of columns) {
        const cell = line.insertCell();
        const value = data.row[data.columns.indexOf(column)];
        const peer = rows[1-i];
        cell.textContent = value === undefined ? '—' : value === null ? 'NULL' : String(value);
        cell.title = cell.textContent;
        if (!peer.row || value !== peer.row[peer.columns.indexOf(column)]) cell.className = 'changed';
      }
    }
    host.replaceChildren(grid);
  } finally {
    busy(false);
    poll();
  }
};

//The WAL panel and the editor share a single explicit transaction per session.
let wal, walVersion = 0;
$('tx-indicator').onclick = () => tab('wal');
$('wal-refresh').onclick = readWal;
$('pg-copy').onclick = async () => {
  const pg = wal?.pgwire;
  if (!pg) return;
  const command = 'psql -X -h 127.0.0.1 -p ' + pg.port + ' -U local -d ferrodb';
  try {
    await navigator.clipboard.writeText(command);
    notify('psql command copied.');
  } catch { notify(command); }
};
for (const control of all('[data-tx]')) control.onclick = () => transact(control.dataset.tx);
function updateControls() {
  $('collect-all').disabled = $('collect-table').disabled = running || !tables.length || wal?.state === 'faulted';
  $('probe-go').disabled = running || !tables.length || wal?.state === 'faulted';
  const idle = wal?.state === 'idle';
  const active = wal?.state === 'active' && wal.owned;
  for (const button of all('[data-tx]')) {
    const outside = button.dataset.tx === 'begin' || button.dataset.tx === 'checkpoint';
    button.disabled = running || !(outside ? idle : active);
  }
  $('compact').disabled = $('flush').disabled = running || !idle;
}
async function readWal() {
  const version = ++walVersion;
  try {
    const peer = sessionName === 'A' ? 'B' : 'A';
    const [data, other] = await Promise.all([api('wal'), api('wal', undefined, peer)]);
    if (version !== walVersion) return;
    states[peer].wal = other;
    const ended = wal?.state === 'active' && data.tx_id !== wal.tx_id;
    if (ended && wal.owned && !running) notify('The transaction ended outside the editor. Check its WAL events before writing.', true);
    const changed = data.pgwire && data.mvcc?.current !== wal?.mvcc?.current;
    renderWal(data);
    if ((ended || changed) && !running && data.state === 'idle') {
      try { await status(); } catch (err) { notify(err.message, true); }
    }
  } catch (err) {
    if (version !== walVersion) return;
    $('pg-panel').hidden = true;
    $('tx-state').textContent = 'Unavailable';
    $('tx-id').textContent = '';
    $('wal-summary').replaceChildren();
    $('snapshot-panel').hidden = true;
    wal = undefined;
    $('wal-log').replaceChildren(element('div', 'no-objects error', err.message));
    $('tx-indicator').lastElementChild.textContent = 'WAL unavailable';
    for (const control of all('[data-tx]')) control.disabled = true;
  }
}
async function transact(action) {
  if (running) return;
  busy(true);
  walVersion++;
  try {
    const data = await api('transaction', {action});
    renderWal(data);
    notify({begin:'Transaction started',commit:'Transaction committed',rollback:'Transaction rolled back',
      checkpoint:'Checkpoint complete'}[action]);
    try { await status(); }
    catch (err) { notify('Schema refresh failed. ' + err.message, true); }
    if (view === 'page') inspectPage(inspected);
  } catch (err) {
    notify(err.message, true);
    await readWal();
  } finally {
    busy(false);
    poll();
  }
}
function renderWal(data) {
  wal = data;
  states[sessionName].wal = data;
  for (const slot of all('[data-session]')) {
    const name = slot.dataset.session;
    const tx = states[name].wal?.tx_id;
    slot.title = 'Session ' + name + (tx == null ? ' · Auto-commit' : ' · TX ' + tx);
    slot.classList.toggle('open', tx != null);
  }
  updateControls();
  const active = wal.state === 'active';
  const state = $('tx-state');
  state.textContent = wal.state.toUpperCase();
  state.className = 'badge ' + (active ? 'pending' : wal.state === 'idle' ? 'index' : 'faulted');
  const text = active ? 'TX ' + wal.tx_id : '';
  $('tx-id').textContent = sessionName + (text ? ' · ' + text : '');
  const indicator = $('tx-indicator');
  indicator.className = wal.state;
  indicator.lastElementChild.textContent = text || (wal.state === 'faulted' ? 'Faulted' : 'Transactions');
  if (view !== 'wal') return;
  $('db-uuid').textContent = 'UUID  ' + wal.db_uuid;
  const stats = metrics([
    ['Current LSN', wal.lsn], ['Checkpoint LSN', wal.checkpoint_lsn],
    ['WAL size', number(wal.wal_bytes) + ' B'], ['Transaction ID', wal.tx_id ?? '—']
  ]);
  $('wal-summary').replaceChildren(stats);
  const pg = wal.pgwire;
  $('pg-panel').hidden = false;
  $('pg-endpoint').textContent = pg ? pg.host + ':' + pg.port : 'Disabled';
  $('pg-clients').textContent = pg ? number(pg.clients) + (pg.clients === 1 ? ' client' : ' clients') + ' · Local trust' : 'Start with --pg-port 5433 to connect a local client';
  $('pg-copy').hidden = !pg;
  $('snapshot-panel').hidden = !wal.mvcc;
  if (wal.mvcc) {
    const {current, oldest, active, retained_versions, conflicts} = wal.mvcc;
    $('wal-summary').append(metrics([
      ['Committed version', current], ['Oldest snapshot', oldest ?? '—'],
      ['Retained versions', retained_versions], ['Write conflicts', conflicts]
    ]));
    $('active-snapshots').textContent = plural(active.length, 'active snapshot') +
      (active.length ? ' · ' + active.map(v => 'TX ' + v.tx_id + ' @ ' + v.snapshot).join(' · ') : '');
    $('read-views').replaceChildren(...['A','B'].map(name => {
      const tx = states[name].wal;
      const label = tx?.tx_id == null ? 'Auto-commit' : 'TX ' + tx.tx_id + ' @ ' + tx.snapshot;
      return element(name === sessionName ? 'strong' : 'span', '', name + '  ' + label);
    }));
  }
  if (wal.state === 'faulted') $('wal-summary').append(element('div','log-warning',
    (wal.fault || 'Database faulted.') + ' Stop writing and reopen the database to recover.'));
  const host = $('wal-log');
  if (!wal.events.length) return empty(host, 'log', 'No WAL events', 'Begin a transaction or write data to inspect recent log records.');
  const timeline = element('table');
  const head = timeline.createTHead().insertRow();
  for (const title of ['LSN ↓', 'Record', 'Transaction ID', 'Page ID']) head.append(element('th','',title));
  const body = timeline.createTBody();
  for (const event of wal.events.slice().reverse()) {
    const row = body.insertRow();
    row.insertCell().textContent = event.lsn;
    row.insertCell().append(element('span','event ' + event.kind.toLowerCase(),event.kind));
    row.insertCell().textContent = event.tx_id || '—';
    const page = row.insertCell();
    if (event.page_id == null) page.textContent = '—';
    else page.append(button('P' + event.page_id,'page',() => openPage(event.page_id)));
  }
  host.replaceChildren(timeline);
}

//Polling only reads counters and cached page metadata.
let polling = false, lastPool, selectedFrame, poolVersion = 0;
function renderBuffer(pool) {
  const {frames, capacity, hits, misses, hit_rate, disk_reads, disk_writes, evictions} = pool;
  const used = frames.filter(f => f.id != null);
  const dirty = used.filter(f => f.dirty).length;
  const rate = (hit_rate * 100).toFixed(1) + '%';
  $('cached').style.width = (used.length-dirty) * 100 / capacity + '%';
  $('modified').style.width = dirty * 100 / capacity + '%';
  $('usage').textContent = used.length + '/' + capacity + ' frames';
  $('cache').textContent = rate + ' hit rate';
  if (view !== 'buffer') return;
  $('pool-label').textContent = capacity + ' frames · ' + dirty + ' dirty';
  $('counters').replaceChildren(...metrics([
    ['Hit rate', rate], ['Hits', number(hits)], ['Misses', number(misses)],
    ['Disk reads', number(disk_reads)], ['Disk writes', number(disk_writes)], ['Evictions', number(evictions)]
  ]).children);
  const host = $('frames');
  for (let i = 0; i < capacity; i++) {
    let frame = host.children[i];
    if (!frame) {
      frame = element('button');
      frame.onclick = () => {
        selectedFrame = i;
        $('frame-info').textContent = frame.title;
        if (frame.dataset.page) openPage(Number(frame.dataset.page));
      };
      host.append(frame);
    }
    const page = frames[i];
    const state = page?.id == null ? 'free' : page.dirty ? 'dirty' : 'clean';
    frame.dataset.page = page?.id ?? '';
    const text = state === 'free' ? '—' : 'P' + page.id;
    if (text !== frame.textContent) frame.textContent = text;
    frame.className = state;
    frame.title = 'Frame ' + i + ' · ' + (state === 'free' ? 'Free' : 'Page ' + page.id + ' · ' + state);
    frame.setAttribute('aria-label', frame.title);
    if (selectedFrame === i) $('frame-info').textContent = frame.title;
  }
  while (host.childElementCount > capacity) host.lastElementChild.remove();
}
async function poll() {
  if (polling || document.hidden) return;
  polling = true;
  const version = ++poolVersion;
  try {
    const pool = await api('buffer');
    if (version !== poolVersion) return;
    lastPool = pool;
    renderBuffer(lastPool);
    if (!$('connection').classList.contains('online')) await status();
  } catch { connection(false); }
  finally { polling = false; }
}
$('flush').onclick = () => transact('checkpoint');
$('compact').onclick = () => {
  if (running || $('flush').disabled) return;
  newDoc('VACUUM;');
  run();
};

function distribution(preferred = current) {
  const selector = $('dist-table'), field = $('dist-field'), body = $('dist-body');
  const table = tableByName(preferred) || tables[0];
  selector.replaceChildren(...tables.map(t => new Option(t.name, t.name)));
  body.replaceChildren();
  selector.disabled = !table;
  const selected = field.value;
  field.replaceChildren();
  if (!table) {
    field.disabled = true;
    empty(body, 'table', 'No tables', 'Create a table or load the sample database.');
    return;
  }
  selector.value = table.name;
  const stats = table.statistics;
  field.disabled = !stats;
  if (!stats) {
    empty(body, 'column', 'Column statistics unavailable',
      'Analyze the table to collect distinct counts, value ranges and histograms. Row changes invalidate this snapshot.');
    return;
  }
  const columns = stats.columns;
  field.replaceChildren(...columns.map(c => new Option(c.name, c.name)));
  const col = columns.find(c => c.name === selected) || columns[0];
  field.value = col.name;
  const label = v => v == null ? '—' : JSON.stringify(v);
  const summary = metrics([['Rows', number(stats.rows)], ['Distinct values', number(col.ndv)],
    ['NULLs', number(col.nulls)], ['Minimum', label(col.min)], ['Maximum', label(col.max)]]);
  for (const value of summary.querySelectorAll('strong')) value.title = value.textContent;
  body.append(summary);
  if (!col.buckets.length) {
    body.append(element('div', 'no-objects', 'No non-NULL values to bucket.'));
    return;
  }
  const head = element('div', 'row log-label');
  head.append(element('span', 'caps', 'Equi-depth histogram'), element('span', 'muted', 'Bar length shows row count relative to the largest bucket.'));
  const grid = element('table');
  const headers = grid.createTHead().insertRow();
  for (const title of ['#', 'Lower bound', 'Upper bound', 'Rows', 'Distinct']) headers.append(element('th', '', title));
  const rows = grid.createTBody();
  const max = Math.max(...col.buckets.map(b => b.rows), 1);
  col.buckets.forEach((bucket, i) => {
    const row = rows.insertRow();
    for (const val of [i+1, label(bucket.low), label(bucket.high), number(bucket.rows), number(bucket.ndv)]) {
      const cell = row.insertCell();
      cell.textContent = val;
      cell.title = val;
    }
    row.cells[3].style.setProperty('--fraction', 100*bucket.rows/max + '%');
  });
  body.append(head, grid);
}
$('dist-field').onchange = $('dist-table').onchange = () => distribution($('dist-table').value);
for (const scope of ['table','all']) $('collect-' + scope).onclick = async () => {
  if (running || !tables.length) return;
  const name = $('dist-table').value;
  newDoc(scope === 'table' ? 'ANALYZE ' + name + ';' : 'ANALYZE;');
  tab('distribution');
  await run();
  if (view === 'distribution') distribution(name);
};

async function benchmark() {
  if ($('benchmark-run').disabled) return;
  tab('benchmark');
  const count = Number($('volume').value);
  const host = $('bench-body');
  for (const id of ['benchmark-run','bench-shortcut','volume']) $(id).disabled = true;
  empty(host,'history','Running benchmark…','Writing ' + number(count) + ' rows and timing indexed and sequential reads.');
  try {
    const data = await api('benchmark',{rows:count});
    const plot = element('div','chart');
    function compare(title, indexed, scan, label) {
      const section = element('section', 'comparison');
      const lookup = data[indexed + '_us'], baseline = data[scan + '_us'];
      const summary = element('div', 'row', title);
      summary.append(element('strong', '', lookup > 0 ? number(baseline/lookup) + '×' : '—'));
      section.append(summary);
      const limit = Math.max(lookup, baseline, Number.EPSILON);
      for (const [key, method, color] of [[indexed, label, 'var(--fill)'], [scan, 'SEQ_SCAN', 'var(--blue)']]) {
        const time = data[key + '_us'];
        const row = element('div','row');
        row.append(badge(method),element('span','',number(data[key + '_scanned']) + ' scanned'),element('span','push'),element('strong','',micros(time)));
        const svg = vector('svg',{role:'img','aria-label':method + ' ' + micros(time)});
        svg.append(vector('rect',{width:(time/limit*100)+'%',height:'100%',fill:color}));
        if (time > 0 && time/limit < .002) svg.append(vector('line',{x1:0,x2:0,y1:0,y2:13,stroke:color,'stroke-width':2}));
        section.append(row,svg);
      }
      plot.append(section);
    }
    compare('Primary key lookup', 'index', 'seq', 'INDEX_SCAN');
    compare('Secondary index + primary key lookup', 'secondary', 'secondary_seq', 'SECONDARY_INDEX_SCAN');
    plot.append(element('p','', 'Mean latency over ' + plural(data.iterations,'iteration') + '. Each pair uses its own scale. Ratio = sequential / indexed time.'));
    const details = element('table');
    const head = details.createTHead().insertRow();
    for (const title of ['Access path','Scanned','Mean','P50','P95']) head.append(element('th','',title));
    const body = details.createTBody();
    for (const [label,prefix] of [['Primary key','index'], ['Unindexed key','seq'], ['Secondary index','secondary'], ['Unindexed mirror','secondary_seq'], ['LIMIT 10','limit'], ['All rows','full'], ['Hash join','join'], ['GROUP BY','group']]) {
      if (data[prefix + '_us'] == null) continue;
      const row = body.insertRow();
      row.insertCell().textContent = label;
      row.insertCell().textContent = data[prefix + '_scanned'] == null ? '—' : number(data[prefix + '_scanned']);
      row.insertCell().textContent = micros(data[prefix + '_us']);
      for (const suffix of ['_p50_us', '_p95_us']) {
        row.insertCell().textContent = data[prefix + suffix] == null ? '—' : micros(data[prefix + suffix]);
      }
    }
    plot.append(details, element('p','', 'LIMIT 10 and All rows use the same unordered ID projection. Times include result construction. Hash join and GROUP BY run at 10,000 rows.'));
    host.replaceChildren(metrics([
      ['Primary key ratio', number(data.speedup) + '×'],['Rows written', number(data.rows)],
      ['Write time',number(data.write_ms) + ' ms'],['Rows / sec', data.write_ms ? number(Math.round(data.rows*1000/data.write_ms)) : '—']
    ]),plot);
  } catch (err) { empty(host,'error','Benchmark failed',err.message); }
  finally { for (const id of ['benchmark-run','bench-shortcut','volume']) $(id).disabled = false; }
}
$('benchmark-run').onclick = benchmark;
$('bench-shortcut').onclick = benchmark;
empty($('bench-body'),'gauge','Compare query paths','Measure writes, primary and secondary index lookups and full scans. Choose 10,000 rows to include hash join and grouping.');
drawPlan();
async function start() {
  try {
    await status();
    drawGrid();
  } catch (err) {
    connection(false);
    empty($('grid-body'),'error','Cannot open database', err.message,button('Retry','refresh',start));
  }
  poll();
}
start();
readWal();
function monitor() {
  if (!document.hidden && !running) {
    poll();
    readWal();
  }
}
setInterval(monitor, 3000);
document.addEventListener('visibilitychange', monitor);
