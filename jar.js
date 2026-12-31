(() => {
const tab = document.getElementById('tab-jar');

const style = document.createElement('style');
style.textContent = `
  #tab-jar .bar { display: flex; flex-wrap: wrap; align-items: center; gap: 8px; margin-bottom: 8px; }
  #tab-jar button, #tab-jar select { background: #35373c; color: #dbdee1; border: 1px solid #4a4d53; border-radius: 6px; padding: 6px 10px; font-size: 12px; }
  #tab-jar button { cursor: pointer; }
  #tab-jar button:disabled { color: #62666d; cursor: default; }
  #tab-jar .grow { flex: 1; min-width: 160px; }
  #tab-jar .note { font-size: 12px; color: #99AAB5; min-height: 16px; margin: 6px 0; }
  #tab-jar .staged { padding: 10px; margin-bottom: 10px; background: #2b2d31; border-radius: 8px; font-size: 13px; }
  #tab-jar .staged .sub { color: #99AAB5; font-size: 12px; margin-top: 4px; }
  #tab-jar .warn { color: #f0b132; font-size: 12px; margin-top: 10px; line-height: 1.5; }
`;
document.head.append(style);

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
  const data = await (await fetch('/api/jar/' + path)).json();
  if (data.error) throw new Error(data.error);
  return data;
}
async function post(action, ...lines) {
  const res = await fetch('/api/jar/' + action, { method: 'POST', body: lines.join('\n') });
  const data = await res.json();
  if (data.error) throw new Error(data.error);
  return data;
}

const stagedBox = el('div');

async function loadStaged() {
  try {
    const data = await get('staged');
    if (!data.staged) { stagedBox.replaceChildren(); return; }
    stagedBox.replaceChildren(el('div', { className: 'staged' },
      el('div', { textContent: 'Staged: ' + data.file_name }),
      el('div', { className: 'sub', textContent: data.software + ' ' + data.version + ' — ' + data.build + ' — installs at the next restart' }),
      button('Discard', async e => {
        e.target.disabled = true;
        try { await post('discard'); await loadStaged(); } catch (err) { say(err.message); }
      })));
  } catch (e) { /* no staged jar, or couldn't check — not worth erroring over */ }
}

// ---- pickers ----
const softwareSel = select();
const versionSel = select(['', 'Loading versions…']);
const buildSel = select(['', '—']);
const installBtn = button('Install', installChosen);
installBtn.disabled = true;

let versions = [];
let builds = [];

async function loadSoftwares() {
  try {
    const data = await get('softwares');
    softwareSel.replaceChildren(...data.softwares.map(s => new Option(s[0].toUpperCase() + s.slice(1), s)));
    await loadVersions();
  } catch (e) { say(e.message); }
}

async function loadVersions() {
  installBtn.disabled = true;
  versionSel.replaceChildren(new Option('Loading versions…', ''));
  buildSel.replaceChildren(new Option('—', ''));
  try {
    const data = await get('versions?software=' + encodeURIComponent(softwareSel.value));
    versions = data.versions;
    if (!versions.length) { versionSel.replaceChildren(new Option('No versions found', '')); return; }
    versionSel.replaceChildren(...versions.map(v => new Option(v.label, v.id)));
    await loadBuilds();
  } catch (e) {
    versionSel.replaceChildren(new Option('Couldn\u2019t load versions', ''));
    say(e.message);
  }
}

async function loadBuilds() {
  installBtn.disabled = true;
  buildSel.replaceChildren(new Option('Loading builds…', ''));
  try {
    const data = await get('builds?software=' + encodeURIComponent(softwareSel.value) + '&version=' + encodeURIComponent(versionSel.value));
    builds = data.builds;
    if (!builds.length) { buildSel.replaceChildren(new Option('No builds found', '')); return; }
    buildSel.replaceChildren(...builds.map(b => new Option(b.label + (b.channel ? ' (' + b.channel + ')' : '') + ' \u2014 ' + b.file_name, b.index)));
    installBtn.disabled = false;
  } catch (e) {
    buildSel.replaceChildren(new Option('Couldn\u2019t load builds', ''));
    say(e.message);
  }
}

softwareSel.onchange = loadVersions;
versionSel.onchange = loadBuilds;

async function installChosen() {
  if (!confirm('Install this server jar? It replaces the current one at the next restart, and the old jar is kept in ' + 'mc-daemon-old-plugins/.')) return;
  installBtn.disabled = true;
  say('downloading\u2026');
  try {
    const data = await post('install', softwareSel.value, versionSel.value, buildSel.value);
    say(data.message);
    await loadStaged();
  } catch (e) {
    say(e.message);
  }
  installBtn.disabled = false;
}

const view = el('div', {},
  stagedBox,
  el('div', { className: 'bar' }, softwareSel, versionSel, buildSel, installBtn),
  note,
  el('div', { className: 'warn', textContent:
    'Switching software or jumping Minecraft versions can break your world, plugins, and server.properties settings \u2014 back up first. A staged jar only takes effect the next time mc-daemon restarts the server.' }));

tab.append(view);
document.querySelector('[data-tab=jar]').addEventListener('click', () => {
  if (!softwareSel.childElementCount) loadSoftwares();
  loadStaged();
});
})();
