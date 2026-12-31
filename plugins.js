(() => {
const tab = document.getElementById('tab-plugins');

const style = document.createElement('style');
style.textContent = `
  #tab-plugins .bar { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; margin-bottom: 8px; }
  #tab-plugins button, #tab-plugins select, #tab-plugins input[type=text] { background: #35373c; color: #dbdee1; border: 1px solid #4a4d53; border-radius: 6px; padding: 6px 10px; font-size: 12px; }
  #tab-plugins button { cursor: pointer; }
  #tab-plugins button:disabled { color: #62666d; cursor: default; }
  #tab-plugins button.on { background: #5865f2; }
  #tab-plugins .grow { flex: 1; min-width: 160px; }
  #tab-plugins .view { flex: 1; min-height: 0; flex-direction: column; display: flex; }
  #tab-plugins .view[hidden] { display: none; }
  #tab-plugins .rows { flex: 1; overflow-y: auto; }
  #tab-plugins .row { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; padding: 10px; margin-bottom: 6px; background: #2b2d31; border-radius: 8px; font-size: 13px; }
  #tab-plugins .row img { width: 40px; height: 40px; border-radius: 6px; }
  #tab-plugins .sub { color: #99AAB5; font-size: 12px; overflow-wrap: anywhere; }
  #tab-plugins .picker { flex-basis: 100%; }
  #tab-plugins .note { font-size: 12px; color: #99AAB5; min-height: 16px; margin-bottom: 6px; }
`;
document.head.append(style);

// Text is always set as text, never HTML: names come from Modrinth and disk.
function el(tag, props = {}, ...children) {
  const node = Object.assign(document.createElement(tag), props);
  node.append(...children);
  return node;
}
const button = (text, onclick) => el('button', { textContent: text, onclick });
const select = (...options) => el('select', {}, ...options.map(([v, t]) => new Option(t, v)));

const note = el('div', { className: 'note' });
const say = text => { note.textContent = text; };

async function get(path) {
  const data = await (await fetch('/api/plugins/' + path)).json();
  if (data.error) throw new Error(data.error);
  return data;
}
async function post(action, file, project = '') {
  const res = await fetch('/api/plugins/' + action, { method: 'POST', body: file + '\n' + project });
  const data = await res.json();
  if (data.error) throw new Error(data.error);
  return data;
}
// Runs an action with its button disabled, and reports how it went.
async function run(btn, work) {
  btn.disabled = true;
  say('working…');
  try { say((await work()).message); await loadInstalled(); }
  catch (e) { say(e.message); }
  btn.disabled = false;
}

// ---- Installed ----
const filter = el('input', { type: 'text', placeholder: 'Filter', className: 'grow' });
const show = select(['', 'All'], ['untracked', 'Untracked'], ['waiting', 'Update waiting'], ['disabled', 'Disabled']);
const about = el('div', { className: 'sub' });
const installedRows = el('div', { className: 'rows' });
let plugins = [];
let serverKnown = false;

async function consoleCommand(command) {
  await fetch('/api/console/send', { method: 'POST', body: command });
  say('Sent. Progress shows in the daemon window; press Refresh when it finishes.');
}

const installedView = el('div', { className: 'view' },
  el('div', { className: 'bar' }, filter, show,
    button('Refresh', () => loadInstalled()),
    button('Check for updates', () => consoleCommand('update')),
    button('Update and restart', () => {
      if (confirm('Restart the server if updates are found?')) consoleCommand('update now');
    })),
  about, installedRows);

async function loadInstalled() {
  try {
    const data = await get('list');
    plugins = data.plugins;
    serverKnown = !!data.server;
    about.textContent = data.server ? 'Server: ' + data.server
      : 'Server version unknown, so compatibility and updates are unavailable.';
    drawInstalled();
  } catch (e) { say(e.message); }
}

function drawInstalled() {
  const wanted = filter.value.toLowerCase();
  const list = plugins.filter(p =>
    (p.file + ' ' + p.title).toLowerCase().includes(wanted) &&
    (show.value === '' || (show.value === 'untracked' && p.status === 'untracked') ||
      (show.value === 'waiting' && p.staged) || (show.value === 'disabled' && !p.enabled)));
  installedRows.replaceChildren(...list.map(installedRow));
  if (!list.length) installedRows.append(el('div', { className: 'sub', textContent: 'Nothing to show.' }));
}
filter.oninput = show.onchange = drawInstalled;

function installedRow(p) {
  const labels = { tracked: 'tracked', linked: 'linked by hand', untracked: 'untracked' };
  const facts = [labels[p.status], (p.size / 1048576).toFixed(1) + ' MB'];
  if (!p.enabled) facts.push('disabled');
  if (p.staged) facts.push('waiting for restart: ' + p.staged);
  const info = el('div', { className: 'grow' },
    el('div', { textContent: p.title || p.file }),
    el('div', { className: 'sub', textContent: p.title ? p.file : '' }),
    el('div', { className: 'sub', textContent: facts.join(' · ') }));
  const row = el('div', { className: 'row' }, info);

  // Modrinth names have no slash; a GitHub repository is owner/repo.
  const github = p.slug.includes('/');
  if (p.slug) row.append(el('a', { className: 'sub', textContent: github ? 'GitHub' : 'Modrinth', target: '_blank', rel: 'noopener',
    href: github ? 'https://github.com/' + p.slug + '/releases' : 'https://modrinth.com/plugin/' + encodeURIComponent(p.slug) }));
  if (p.status === 'untracked') row.append(button('Link', () => openLink(row, p)));
  if (p.status === 'linked') row.append(button('Unlink', e => run(e.target, () => post('unlink', p.file))));
  if (p.status !== 'untracked' && p.enabled)
    row.append(button('Get latest', e => run(e.target, () => post('latest', p.file))));
  row.append(
    button(p.enabled ? 'Disable' : 'Enable', e => run(e.target, () => post('toggle', p.file))),
    button('Remove', e => {
      if (confirm('Remove ' + p.file + '?')) run(e.target, () => post('remove', p.file));
    }));
  return row;
}

// Choose which Modrinth project or GitHub repository an untracked jar is from.
function openLink(row, p) {
  if (row.querySelector('.picker')) { row.querySelector('.picker').remove(); return; }
  const input = el('input', { type: 'text', value: p.guess, className: 'grow',
    placeholder: 'Search, or paste a Modrinth or GitHub address' });
  const results = el('div');
  const link = (btn, project) => run(btn, () => post('link', p.file, project));
  const find = async () => {
    if (/github\.com\//i.test(input.value)) {
      results.textContent = 'Press "Link what I typed" to use this GitHub repository.';
      return;
    }
    results.textContent = 'searching…';
    try {
      const data = await get('search?all=1&q=' + encodeURIComponent(input.value));
      results.replaceChildren(...data.hits.slice(0, 5).map(h => el('div', { className: 'row' },
        el('div', { className: 'grow' }, el('div', { textContent: h.title }),
          el('div', { className: 'sub', textContent: h.description })),
        button('This one', e => link(e.target, h.project_id)))));
      if (!data.hits.length) results.textContent = 'No matches.';
    } catch (e) { results.textContent = e.message; }
  };
  input.onkeydown = e => { if (e.key === 'Enter') find(); };
  row.append(el('div', { className: 'picker' },
    el('div', { className: 'bar' }, input, button('Search', find),
      button('Link what I typed', e => link(e.target, input.value))),
    results));
  find();
}

// ---- Browse ----
const query = el('input', { type: 'text', placeholder: 'Search Modrinth', className: 'grow' });
const sort = select(['relevance', 'Relevance'], ['downloads', 'Most downloaded'], ['updated', 'Recently updated'], ['newest', 'Newest']);
const everything = el('input', { type: 'checkbox' });
const hits = el('div', { className: 'rows' });
const more = button('Load more', () => search(false));
let offset = 0, latestSearch = 0;

const browseView = el('div', { className: 'view', hidden: true },
  el('div', { className: 'bar' }, query, sort,
    el('label', { className: 'sub' }, everything, ' include incompatible'),
    button('Search', () => search(true))),
  hits);
query.onkeydown = e => { if (e.key === 'Enter') search(true); };
sort.onchange = everything.onchange = () => search(true);

async function search(fresh) {
  const mine = ++latestSearch;
  if (fresh) { offset = 0; hits.replaceChildren(); }
  more.remove();
  say('searching…');
  try {
    const data = await get('search?q=' + encodeURIComponent(query.value) + '&sort=' + sort.value +
      '&offset=' + offset + (everything.checked ? '&all=1' : ''));
    if (mine !== latestSearch) return; // a newer search has started
    offset += data.hits.length;
    data.hits.forEach(h => hits.append(hitRow(h)));
    if (data.hits.length === 20) hits.append(more);
    say(offset ? '' : 'No results.');
  } catch (e) { say(e.message); }
}

function hitRow(h) {
  const have = plugins.some(p => p.slug === h.slug);
  const row = el('div', { className: 'row' });
  if (h.icon_url) row.append(el('img', { src: h.icon_url, alt: '' }));
  row.append(el('div', { className: 'grow' },
    el('div', { textContent: h.title + (have ? '  ✓ installed' : '') }),
    el('div', { className: 'sub', textContent: h.description }),
    el('div', { className: 'sub', textContent: h.downloads.toLocaleString() + ' downloads' })),
    el('a', { className: 'sub', textContent: 'Modrinth', target: '_blank', rel: 'noopener',
      href: 'https://modrinth.com/plugin/' + encodeURIComponent(h.slug) }));
  // Versions load on request, so a page of results is one lookup.
  const choose = button(have ? 'Change version' : 'Choose version', async () => {
    choose.disabled = true;
    try {
      const data = await get('versions?id=' + encodeURIComponent(h.project_id));
      const list = everything.checked || !serverKnown ? data.versions : data.versions.filter(v => v.fits);
      if (!list.length) { say('No version of ' + h.title + ' fits this server.'); choose.disabled = false; return; }
      const picker = select(...list.map(v => [v.id, v.number + (v.fits || !serverKnown ? '' : ' (incompatible)') + ' — ' + v.games.slice(0, 40)]));
      const best = list.find(v => v.best);
      if (best) picker.value = best.id;
      choose.replaceWith(picker, button('Install', e => run(e.target, () => post('install', picker.value, h.project_id))));
    } catch (e) { say(e.message); choose.disabled = false; }
  });
  row.append(choose);
  return row;
}

// ---- Tabs ----
const views = [installedView, browseView];
const tabs = [button('Installed', () => open(0)), button('Browse Modrinth', () => open(1))];
function open(i) {
  views.forEach((v, n) => { v.hidden = n !== i; });
  tabs.forEach((t, n) => t.classList.toggle('on', n === i));
  say('');
  if (i === 0) loadInstalled();
  if (i === 1 && !hits.childElementCount) search(true);
}
tab.append(el('div', { className: 'bar' }, ...tabs), note, ...views);
document.querySelector('[data-tab=plugins]').addEventListener('click', () => open(views.findIndex(v => !v.hidden)));
})();
