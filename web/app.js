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

let tables = [], current = '', view = 'grid', running = false;
let results = [], result, failure, page = 0, filtered = [], filteredText = '';
let recent = [], dbPath = '';
const sql = $('sql');
const tableByName = name => tables.find(t => t.name.toLowerCase() === name.toLowerCase());
const previewSql = name => 'SELECT *\nFROM ' + name + '\nORDER BY ' + tableByName(name).columns.find(c => c.primary).name + '\nLIMIT 100;';

async function api(endpoint, body) {
  const options = body === undefined ? {} : {
    method: 'POST', headers: {'Content-Type': 'application/json'}, body: JSON.stringify(body)
  };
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
const token = /--[^\n]*|\/\*[\s\S]*?(?:\*\/|$)|'(?:[^']|'')*'?|\b(?:CREATE|DROP|TABLES?|SHOW|DESCRIBE|EXPLAIN|INT|PRIMARY|KEY|TEXT|FLOAT|INSERT|INTO|VALUES|SELECT|FROM|WHERE|AND|OR|ORDER|BY|ASC|DESC|LIMIT|UPDATE|SET|DELETE)\b|\b\d+(?:\.\d+)?\b/gi;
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
    run(event.shiftKey);
  }
});

let serial = 1, docId = 1;
const docs = new Map([[docId, sql.value]]);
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
function switchDoc(id) {
  if (docs.has(docId)) docs.set(docId, sql.value);
  docId = id;
  setSql(docs.get(id));
  drawDocs();
}
function newDoc(query) {
  docs.set(++serial, query);
  switchDoc(serial);
}
$('new').onclick = () => newDoc('');
function useTemplate(kind) {
  const table = tableByName(current);
  const values = table?.columns.map(col => String(col.kind).toUpperCase() === 'TEXT' ? "'text'" : col.primary ? table.rows + 1 : 0);
  const templates = {
    select: table ? previewSql(table.name) : 'SELECT * FROM items LIMIT 100;',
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
function selectTable(name) {
  current = name || '';
  $('table-select').value = current;
  drawTables();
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
    for (const {name, kind, primary} of table.columns) {
      const entry = element('div', 'column-row');
      entry.title = name + ' ' + kind + (primary ? ' PRIMARY KEY' : '');
      entry.append(icon(primary ? 'key' : 'column'), element('span', '', name), element('span', 'kind', kind));
      columns.append(entry);
    }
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
async function status(preferred) {
  const info = await api('status');
  const filename = info.path.split(/[\\/]/).at(-1);
  connection(true);
  $('path').textContent = info.display_path || info.path;
  $('path').title = info.path;
  $('file-size').textContent = info.size >= 1048576 ? number(info.size / 1048576) + ' MiB' : number(info.size / 1024) + ' KiB';
  $('order').textContent = 'B+ tree order ' + info.order;
  $('dbname').textContent = filename;
  document.title = filename + ' · FerroDB';
  const first = dbPath !== info.path;
  if (first) {
    dbPath = info.path;
    recent = readLocal('queries.' + dbPath, []);
    if (!Array.isArray(recent)) recent = [];
  }
  tables = info.tables;
  const selected = tableByName(preferred || current) || tables[0];
  $('table-select').replaceChildren(...tables.map(t => new Option(t.name, t.name)));
  if (selected && (first || preferred)) expanded.add(selected.name);
  selectTable(selected?.name);
  if (first && selected && sql.value === 'SHOW TABLES;') setSql(previewSql(selected.name), false);
  if (view === 'tree') loadTree();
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
  for (const id of ['run','explain','sample','refresh']) $(id).disabled = value;
}
async function run(explain = false, sample = false) {
  if (running) return;
  const selected = sql.value.slice(sql.selectionStart, sql.selectionEnd).trim();
  let statement = selected || sql.value.trim();
  if (sample) statement = 'SELECT *\nFROM orders\nORDER BY id;';
  if (!statement) return notify('Enter a SQL statement first.', true);
  //Explain exactly one SELECT, ignoring semicolons in strings and comments.
  if (explain) {
    const structure = statement.replace(/--[^\n]*|\/\*[\s\S]*?\*\/|'(?:[^']|'')*'/g, token =>
      token.startsWith("'") ? "''" : ' ').trim().replace(/;$/, '');
    if (!/^(?:EXPLAIN\s+)?SELECT\b/i.test(structure) || structure.includes(';')) {
      return notify('Highlight one SELECT statement to explain.', true);
    }
    if (!/^EXPLAIN\b/i.test(structure)) statement = 'EXPLAIN ' + statement;
  }
  busy(true);
  activity(sample ? 'Loading sample…' : 'Running…', 'history');
  failure = null;
  try {
    const output = await api(sample ? 'sample' : 'query', sample ? {} : {sql: statement});
    results = output.results;
    if (!results.length) throw new Error('No SQL statement returned a result.');
    if (sample) {
      if (sql.value.trim() && sql.value.trim() !== 'SHOW TABLES;' && sql.value !== statement) newDoc(statement);
      else setSql(statement, false);
      $('filter').value = '';
    }
    remember(statement);
    $('result-select').replaceChildren(...results.map((r,i) => new Option('Result ' + (i + 1) + ' · ' + r.plan, i)));
    const requested = results.at(-1).table;
    const next = explain || /^EXPLAIN\b/i.test(statement) ? 'plan' : view === 'tree' && requested && !sample ? 'tree' : 'grid';
    try { await status(sample ? 'orders' : requested); }
    catch (err) { notify('Query completed. Schema refresh failed: ' + err.message, true); }
    chooseResult(results.length - 1);
    if (view !== next) tab(next);
    if (next === 'tree') notify('Query completed · ' + plural(result.affected, 'row') + ' affected');
  } catch (err) {
    results = [];
    result = null;
    failure = err.message;
    $('stats').replaceChildren();
    activity('Query failed', 'error');
    tab('grid');
    drawGrid();
    drawPlan();
    //A successful prefix of a batch is visible even on a later runtime error.
    try { await status(); } catch { connection(false); }
  } finally { busy(false); poll(); }
}
$('run').onclick = () => run();
$('explain').onclick = () => run(true);
$('sample').onclick = () => run(false, true);

function badge(plan) {
  return element('span', 'badge' + (plan === 'INDEX_SCAN' ? ' index' : ''), plan);
}
function chooseResult(index) {
  result = results[index];
  $('result-select').value = index;
  if (result.table && tableByName(result.table)) selectTable(tableByName(result.table).name);
  $('find').value = filteredText = '';
  page = 0;
  filtered = result.rows;
  activity('Success');
  $('stats').replaceChildren(
    badge(result.plan), element('span', '', micros(result.elapsed_ms === undefined ? result.elapsed_us : result.elapsed_ms * 1000)),
    element('span', '', plural(result.rows.length, 'row')), element('span', '', number(result.affected) + ' affected'),
    element('span', '', number(result.scanned_rows) + ' scanned'), element('span', '', plural(result.page_reads, 'page read'))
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
    const isNum = column ? column.kind !== 'TEXT' : typeof rows[0]?.[i] === 'number';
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
      cell.textContent = cell.title = String(value);
      cell.tabIndex = 0;
      if (numeric[j]) cell.className = 'numeric';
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
$('find').oninput = event => {
  filteredText = event.target.value.toLowerCase();
  filtered = filteredText ? result.rows.filter(row => row.some(value => String(value).toLowerCase().includes(filteredText))) : result.rows;
  page = 0;
  drawGrid();
};
$('copy').onclick = async () => {
  const tsv = [result.columns,...filtered].map(row => row.map(value => {
    const text = String(value);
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
  const trace = element('div', 'trace');
  trace.append(icon('db'), element('span', 'plan-name', result.table || 'Catalog'), icon('arrow'), badge(result.plan));
  const method = result.plan === 'INDEX_SCAN' ? 'Primary key lookup or range scan' :
    result.plan === 'SEQ_SCAN' ? 'Sequential scan of table rows' : 'Direct operation';
  trace.append(element('span', 'muted', method));
  pane.replaceChildren(trace, metrics([
    ['Estimated cost',number(result.estimated_cost)],['Rows scanned',number(result.scanned_rows)],
    ['Page reads',number(result.page_reads)],['Elapsed',micros(result.elapsed_us)]
  ]));
  const grid = element('table');
  const body = grid.createTBody();
  const details = result.columns.some(c => /estimated|plan|cost/i.test(c)) && result.rows.length === 1
    ? result.columns.map((c,i) => [c, result.rows[0][i]])
    : [['Output', plural(result.rows.length, 'row')], ['Columns', result.columns.join(', ') || '—']];
  for (const [label, value] of details) {
    const row = body.insertRow();
    row.insertCell().textContent = label;
    row.insertCell().textContent = value;
  }
  pane.append(grid);
}


//Lay out child subtrees before centering each parent above its descendants.
let graph, treeVersion = 0, panning, pendingFrame;
let tx = 0, ty = 0, zoom = 1, fitted = true;
function layout(data) {
  const nodes = new Map();
  const gap = 38;
  for (let depth = data.levels.length - 1; depth >= 0; depth--) {
    for (const page of data.levels[depth]) {
      const cells = page.keys.length ? page.keys.map(String) : ['∅'];
      const widths = cells.map(key => Math.max(30, key.length * 7.5 + 16));
      const width = Math.max(52, widths.reduce((a,b) => a + b, 0));
      if (widths.length === 1) widths[0] = width;
      const children = page.children.map(id => nodes.get(id));
      const childWidth = children.reduce((sum, c) => sum + c.span + gap, -gap);
      nodes.set(page.id, {...page, cells, widths, children, width, childWidth,
        span: Math.max(width, childWidth), y: depth * 106 + 22});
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
  return {nodes, width: root.span, height: (data.levels.length - 1) * 106 + 56};
}
function drawGraph() {
  if (!graph || view !== 'tree') return;
  const host = $('canvas');
  const w = host.clientWidth, h = host.clientHeight;
  const links = document.createDocumentFragment();
  const shapes = document.createDocumentFragment();
  const showText = zoom > .12 || graph.nodes.size < 1200;
  for (const node of graph.nodes.values()) {
    const {x,y,width,cells,widths} = node;
    const left = x - width / 2, right = left + width;
    if (tx + zoom * (x + node.span / 2 + 40) < 0 || tx + zoom * (x - node.span / 2 - 40) > w) continue;
    if (ty + zoom * (y + 106) < 0 || ty + zoom * (y - 22) > h) continue;
    for (const child of node.children) {
      links.append(vector('path', {d: 'M' + x + ' ' + (y+32) + 'V' + (y+59) + 'H' + child.x + 'V' + (child.y-19)}));
    }
    if (node.next != null) {
      const target = graph.nodes.get(node.next);
      if (target) links.append(vector('path', {class: 'link', d: 'M' + (right+2) + ' ' + (y+16) + 'H' + (target.x-target.width/2-3)}));
    }
    if (tx + zoom * right < 0 || tx + zoom * left > w) continue;
    const g = vector('g', {'data-page': node.id});
    g.append(vector('title', {}, 'Page ' + node.id + ' · ' + cells.join(', ')),
      vector('rect', {x: left, y, width, height: 32, rx: 5, class: node.leaf ? 'leaf' : 'internal'}));
    if (showText) {
      g.append(vector('text', {x, y: y-7, class:'page'}, 'P' + node.id));
      let edge = left;
      for (let j = 0; j < cells.length; j++) {
        if (j) g.append(vector('line',{x1:edge,x2:edge,y1:y,y2:y+32}));
        g.append(vector('text', {x:edge+widths[j]/2, y:y+20}, cells[j]));
        edge += widths[j];
      }
    }
    shapes.append(g);
  }
  $('topology').setAttribute('transform', 'translate(' + tx + ' ' + ty + ') scale(' + zoom + ')');
  $('topology').replaceChildren(links, shapes);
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
  $('tree-empty').replaceChildren();
  $('tree-info').textContent = '';
  $('topology').replaceChildren();
  graph = null;
  if (!name) return empty($('tree-empty'),'tree','No indexes yet','Create a table to inspect its primary key.');
  try {
    const data = await api('tree?table=' + encodeURIComponent(name));
    if (version !== treeVersion) return;
    graph = layout(data);
    $('tree-info').textContent = plural(data.levels.length,'level') + ' · ' + plural(graph.nodes.size,'page');
    fitTree();
    poll();
  } catch (err) {
    if (version === treeVersion) empty($('tree-empty'),'error','Cannot inspect tree',err.message);
  }
}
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
  $('graph').setPointerCapture(event.pointerId);
  panning = {x: event.clientX - tx, y: event.clientY - ty};
};
$('graph').onpointermove = event => {
  if (!panning) return;
  tx = event.clientX - panning.x;
  ty = event.clientY - panning.y;
  fitted = false;
  redraw();
};
$('graph').onlostpointercapture = () => panning = null;
new ResizeObserver(() => fitted ? fitTree() : redraw()).observe($('canvas'));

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
      frame.onclick = () => { selectedFrame = i; $('frame-info').textContent = frame.title; };
      host.append(frame);
    }
    const page = frames[i];
    const state = page?.id == null ? 'free' : page.dirty ? 'dirty' : 'clean';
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
$('flush').onclick = async () => {
  $('flush').disabled = true;
  try {
    lastPool = await api('checkpoint', {});
    poolVersion++;
    renderBuffer(lastPool);
    await status();
    notify('Checkpoint complete');
  } catch (err) { notify(err.message, true); }
  finally { $('flush').disabled = false; }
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
    const limit = Math.max(data.index_us, data.seq_us, Number.EPSILON);
    function bar(label, time, scanned, color) {
      const row = element('div','row');
      row.append(badge(label),element('span','',number(scanned) + ' scanned'),element('span','push'),element('strong','',micros(time)));
      const svg = vector('svg',{role:'img','aria-label':label + ' ' + micros(time)});
      svg.append(vector('rect',{width:(time/limit*100)+'%',height:'100%',fill:color}));
      if (time > 0 && time/limit < .002) svg.append(vector('line',{x1:0,x2:0,y1:0,y2:13,stroke:color,'stroke-width':2}));
      plot.append(row,svg);
    }
    bar('INDEX_SCAN',data.index_us,data.index_scanned,'var(--fill)');
    bar('SEQ_SCAN',data.seq_us,data.seq_scanned,'var(--blue)');
    plot.append(element('p','', 'Mean latency per query over ' + plural(data.iterations,'iteration') + '. Shorter bars indicate faster reads.'));
    host.replaceChildren(metrics([
      ['Speedup', number(data.speedup) + '×'],['Rows written', number(data.rows)],
      ['Write time',number(data.write_ms) + ' ms'],['Rows / sec', data.write_ms ? number(Math.round(data.rows*1000/data.write_ms)) : '—']
    ]),plot);
  } catch (err) { empty(host,'error','Benchmark failed',err.message); }
  finally { for (const id of ['benchmark-run','bench-shortcut','volume']) $(id).disabled = false; }
}
$('benchmark-run').onclick = benchmark;
$('bench-shortcut').onclick = benchmark;
empty($('bench-body'),'gauge','Compare query paths','Select a row count to measure writes, primary key lookups and full scans.');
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
setInterval(poll, 3000);
document.addEventListener('visibilitychange', poll);
