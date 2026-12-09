// SQL Studio: browses and edits the database over the same Hrana API apps use.
const PIPELINE = new URL('../v2/pipeline', location.href);
const TOKEN_KEY = 'obelisknet-sql-token';
const PAGE = 100;

const $ = (id) => document.getElementById(id);
const el = (tag, props = {}, ...children) => {
    const node = Object.assign(document.createElement(tag), props);
    node.append(...children.filter((child) => child !== null && child !== undefined));
    return node;
};
const quote = (name) => `"${name.replaceAll('"', '""')}"`;

let token = sessionStorage.getItem(TOKEN_KEY);
let writable = true;

class AuthError extends Error {}

async function pipeline(requests) {
    const headers = { 'Content-Type': 'application/json' };
    if (token) headers.Authorization = `Bearer ${token}`;
    const response = await fetch(PIPELINE, { method: 'POST', headers, body: JSON.stringify({ requests }) });
    if (response.status === 401 || response.status === 403) throw new AuthError(await response.text());
    const body = await response.json().catch(() => ({}));
    if (!response.ok) throw new Error(body.message ?? `HTTP ${response.status}`);
    writable = response.headers.get('obelisknet-sql-access') !== 'read';
    $('access').textContent = writable ? '' : 'read-only';
    return body.results;
}

// Runs one statement; `args` are Hrana values.
async function execute(sql, args = []) {
    const [result] = await pipeline([{ type: 'execute', stmt: { sql, args } }]);
    if (result.type === 'error') throw new Error(result.error.message);
    return result.response.result;
}

const hranaText = (value) => ({ type: 'text', value });

function display(value) {
    switch (value.type) {
        case 'null': return 'NULL';
        case 'blob': return `blob (${Math.floor(value.base64.length * 3 / 4)} bytes)`;
        default: return String(value.value);
    }
}

function resultTable(result, onRow) {
    if (!result.cols.length) return el('p', { className: 'hint' }, `${result.affected_row_count} rows affected`);
    const head = el('tr', {}, ...result.cols.map((col) => el('th', { title: col.decltype ?? '' }, col.name ?? '')));
    const body = el('tbody');
    result.rows.forEach((row, index) => {
        const tr = el('tr', {}, ...row.map((value) => el('td', {
            className: value.type === 'null' ? 'null' : (value.type === 'integer' || value.type === 'float' ? 'num' : ''),
            title: display(value),
        }, display(value))));
        if (onRow) tr.onclick = () => onRow(index);
        body.append(tr);
    });
    return el('div', { className: 'scroll' }, el('table', {}, el('thead', {}, head), body));
}

// Schema sidebar.
let schema = [];
let current = null;

async function loadSchema() {
    const result = await execute(
        "SELECT type, name, sql FROM sqlite_schema WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' ORDER BY type, name");
    schema = result.rows.map(([type, name, sql]) => ({ type: type.value, name: name.value, sql: sql.value ?? '' }));
    const aside = $('schema');
    aside.replaceChildren();
    for (const type of ['table', 'view']) {
        const items = schema.filter((item) => item.type === type);
        if (!items.length) continue;
        aside.append(el('h4', {}, `${type}s`));
        for (const item of items) {
            const link = el('a', { href: `#${encodeURIComponent(item.name)}` }, item.name);
            if (current?.name === item.name) link.className = 'active';
            aside.append(link);
        }
    }
    if (!schema.length) aside.append(el('p', { className: 'hint' }, 'No tables yet.'));
}

async function openTable(name) {
    const item = schema.find((entry) => entry.name === name);
    if (!item) return;
    const info = await execute('SELECT name, type, pk, "notnull", dflt_value FROM pragma_table_info(?) ORDER BY cid', [hranaText(name)]);
    const columns = info.rows.map(([col, type, pk, notnull, dflt]) => ({
        name: col.value, type: type.value ?? '', pk: Number(pk.value), notnull: notnull.value === '1', dflt: dflt.value ?? null,
    }));
    const rowid = item.type === 'table' && !/without\s+rowid/i.test(item.sql);
    const keys = columns.filter((col) => col.pk > 0).sort((a, b) => a.pk - b.pk).map((col) => col.name);
    current = { name, item, columns, rowid, keys, editable: item.type === 'table' && (rowid || keys.length > 0), page: 0, sort: null, desc: false, filter: { column: '', op: 'contains', value: '' } };
    for (const link of $('schema').querySelectorAll('a')) link.classList.toggle('active', link.textContent === name);
    await renderTable();
}

function where() {
    const { column, op, value } = current.filter;
    if (!column) return { sql: '', args: [] };
    const col = quote(column);
    if (op === 'null') return { sql: ` WHERE ${col} IS NULL`, args: [] };
    if (op === 'contains') return { sql: ` WHERE CAST(${col} AS TEXT) LIKE '%' || ? || '%'`, args: [hranaText(value)] };
    return { sql: ` WHERE ${col} = ?`, args: [hranaText(value)] };
}

async function renderTable() {
    const container = $('table');
    const filter = where();
    const order = current.sort ? ` ORDER BY ${quote(current.sort)}${current.desc ? ' DESC' : ''}` : '';
    const select = current.rowid ? 'rowid AS "__rowid", *' : '*';
    let rows, count;
    try {
        [rows, count] = await Promise.all([
            execute(`SELECT ${select} FROM ${quote(current.name)}${filter.sql}${order} LIMIT ${PAGE} OFFSET ${current.page * PAGE}`, filter.args),
            execute(`SELECT count(*) FROM ${quote(current.name)}${filter.sql}`, filter.args),
        ]);
    } catch (e) {
        container.replaceChildren(el('p', { className: 'error' }, e.message));
        return;
    }
    const total = Number(count.rows[0][0].value);
    const shown = { ...rows, cols: rows.cols.slice(current.rowid ? 1 : 0), rows: rows.rows.map((row) => row.slice(current.rowid ? 1 : 0)) };
    const table = resultTable(shown, current.editable && writable ? (index) => editRow(rows.rows[index]) : null);
    table.querySelectorAll('th').forEach((th, index) => {
        const name = shown.cols[index].name;
        if (current.sort === name) th.textContent += current.desc ? ' ▾' : ' ▴';
        th.onclick = () => {
            current.desc = current.sort === name && !current.desc;
            current.sort = name;
            renderTable();
        };
    });

    const column = el('select', {}, el('option', { value: '' }, 'Filter column'),
        ...current.columns.map((col) => el('option', { value: col.name, selected: col.name === current.filter.column }, col.name)));
    const op = el('select', {}, ...[['contains', 'contains'], ['eq', '='], ['null', 'is NULL']]
        .map(([value, label]) => el('option', { value, selected: value === current.filter.op }, label)));
    const value = el('input', { value: current.filter.value, placeholder: 'value' });
    const apply = el('button', {}, 'Apply');
    apply.onclick = () => {
        current.filter = { column: column.value, op: op.value, value: value.value };
        current.page = 0;
        renderTable();
    };
    value.onkeydown = (event) => { if (event.key === 'Enter') apply.onclick(); };
    const pages = Math.max(1, Math.ceil(total / PAGE));
    const prev = el('button', { disabled: current.page === 0 }, '‹');
    const next = el('button', { disabled: current.page + 1 >= pages }, '›');
    prev.onclick = () => { current.page--; renderTable(); };
    next.onclick = () => { current.page++; renderTable(); };
    const insert = current.editable && writable ? el('button', {}, 'Insert row') : null;
    if (insert) insert.onclick = () => editRow(null);
    const reason = current.item.type === 'view' ? 'Views are read-only.'
        : !writable ? 'Read-only token.' : !current.editable ? 'No primary key or rowid: rows cannot be edited.' : 'Click a row to edit it.';
    container.replaceChildren(
        el('h3', {}, current.name),
        el('div', { className: 'bar' }, column, op, value, apply, el('span', { className: 'hint' }, `${total} rows`), prev, el('span', {}, `${current.page + 1} / ${pages}`), next, insert),
        table,
        el('p', { className: 'hint' }, reason),
        el('details', {}, el('summary', {}, 'DDL'), el('pre', {}, current.item.sql)),
    );
}

// Row editor: every save is one statement whose WHERE includes the old values.
function editRow(row) {
    const dialog = $('editor');
    const values = row ? (current.rowid ? row.slice(1) : row) : null;
    $('editor-title').textContent = row ? `Edit row of ${current.name}` : `Insert into ${current.name}`;
    $('editor-error').textContent = '';
    $('editor-delete').hidden = !row;
    const fields = current.columns.map((col, index) => {
        const value = values?.[index];
        const initial = value ? value.type : 'default';
        const type = el('select', {}, ...(row ? [] : [el('option', { value: 'default' }, 'default')]),
            ...['null', 'integer', 'float', 'text', 'blob'].map((t) => el('option', { value: t, selected: t === initial }, t)));
        const input = el('textarea', { rows: 1, value: value && value.type !== 'null' ? (value.type === 'blob' ? value.base64 : String(value.value)) : '' });
        const sync = () => { input.disabled = type.value === 'null' || type.value === 'default'; };
        type.onchange = sync;
        sync();
        return { col, type, input, label: el('label', {}, el('span', {}, `${col.name} ${col.type}${col.pk ? ' · key' : ''}`), el('div', { className: 'bar' }, type, input)) };
    });
    $('editor-fields').replaceChildren(...fields.map((field) => field.label));
    const toValue = ({ type, input }) => {
        switch (type.value) {
            case 'null': return { type: 'null' };
            case 'integer':
                if (!/^-?\d+$/.test(input.value.trim())) throw new Error(`${input.value} is not an integer`);
                return { type: 'integer', value: input.value.trim() };
            case 'float': {
                const number = Number(input.value);
                if (input.value.trim() === '' || Number.isNaN(number)) throw new Error(`${input.value} is not a number`);
                return { type: 'float', value: number };
            }
            case 'blob': return { type: 'blob', base64: input.value.trim() };
            default: return hranaText(input.value);
        }
    };
    const match = () => {
        const conditions = [];
        const args = [];
        if (current.rowid) {
            conditions.push('rowid = ?');
            args.push(row[0]);
        }
        current.columns.forEach((col, index) => {
            conditions.push(`${quote(col.name)} IS ?`);
            args.push(values[index]);
        });
        return { sql: conditions.join(' AND '), args };
    };
    dialog.onclose = async () => {
        const action = dialog.returnValue;
        if (action !== 'save' && action !== 'delete') return;
        try {
            let result;
            if (action === 'delete') {
                const condition = match();
                result = await execute(`DELETE FROM ${quote(current.name)} WHERE ${condition.sql}`, condition.args);
            } else if (row) {
                const set = fields.map((field) => ({ field, value: toValue(field) }));
                const condition = match();
                result = await execute(
                    `UPDATE ${quote(current.name)} SET ${set.map(({ field }) => `${quote(field.col.name)} = ?`).join(', ')} WHERE ${condition.sql}`,
                    [...set.map(({ value }) => value), ...condition.args]);
            } else {
                const set = fields.filter((field) => field.type.value !== 'default');
                const sql = set.length
                    ? `INSERT INTO ${quote(current.name)} (${set.map((field) => quote(field.col.name)).join(', ')}) VALUES (${set.map(() => '?').join(', ')})`
                    : `INSERT INTO ${quote(current.name)} DEFAULT VALUES`;
                result = await execute(sql, set.map(toValue));
            }
            if (result.affected_row_count !== 1) throw new Error('The row changed or disappeared meanwhile; reload and try again.');
            await renderTable();
        } catch (e) {
            $('editor-error').textContent = e.message;
            dialog.showModal();
        }
    };
    dialog.showModal();
}

// Console and migrations.
async function runConsole() {
    const output = $('console-result');
    const sql = $('sql').value.trim();
    if (!sql) return;
    output.replaceChildren(el('p', { className: 'hint' }, 'Running…'));
    try {
        const started = performance.now();
        const result = await execute(sql);
        output.replaceChildren(
            el('p', { className: 'hint' }, `${result.rows.length} rows in ${Math.round(performance.now() - started)} ms`),
            resultTable(result));
        if (!/^\s*select/i.test(sql)) await loadSchema();
    } catch (e) {
        if (e instanceof AuthError) throw e;
        output.replaceChildren(el('p', { className: 'error' }, e.message));
    }
}

async function loadMigrations() {
    const section = $('migrations');
    const exists = await execute("SELECT 1 FROM sqlite_schema WHERE name = 'refinery_schema_history'");
    if (!exists.rows.length) {
        section.replaceChildren(el('p', { className: 'hint' }, 'No migrations applied.'));
        return;
    }
    const history = await execute('SELECT version, name, applied_on, checksum FROM refinery_schema_history ORDER BY version');
    section.replaceChildren(el('h3', {}, 'Applied migrations'), resultTable(history));
}

// Navigation and authentication.
function show(view) {
    for (const button of document.querySelectorAll('header nav button')) button.classList.toggle('active', button.dataset.view === view);
    for (const section of document.querySelectorAll('.view')) section.hidden = section.id !== view;
    if (view === 'migrations') guard(loadMigrations());
}

async function guard(promise) {
    try {
        await promise;
    } catch (e) {
        if (e instanceof AuthError) {
            if (token) $('login-error').textContent = 'The token was rejected.';
            token = null;
            sessionStorage.removeItem(TOKEN_KEY);
            $('login').hidden = false;
            for (const section of document.querySelectorAll('.view')) section.hidden = true;
        } else {
            $('table').replaceChildren(el('p', { className: 'error' }, e.message));
        }
    }
}

async function start() {
    $('login').hidden = true;
    $('signout').hidden = !token;
    show('tables');
    await loadSchema();
    const name = decodeURIComponent(location.hash.slice(1));
    if (name) await openTable(name);
}

document.querySelectorAll('header nav button').forEach((button) => { button.onclick = () => show(button.dataset.view); });
$('run').onclick = () => guard(runConsole());
$('sql').onkeydown = (event) => { if (event.key === 'Enter' && (event.ctrlKey || event.metaKey)) guard(runConsole()); };
$('login-form').onsubmit = (event) => {
    event.preventDefault();
    token = $('token').value.trim();
    sessionStorage.setItem(TOKEN_KEY, token);
    guard(start());
};
$('signout').onclick = () => {
    sessionStorage.removeItem(TOKEN_KEY);
    location.reload();
};
window.onhashchange = () => guard(openTable(decodeURIComponent(location.hash.slice(1))));
guard(start());
