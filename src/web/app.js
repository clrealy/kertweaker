'use strict';
(() => {
  // ------------------------------------------------------------------ helpers
  const $ = (sel) => document.querySelector(sel);

  /** Build DOM without innerHTML, so log lines and paths can never inject markup. */
  function h(tag, attrs, ...kids) {
    const el = document.createElement(tag);
    for (const [k, v] of Object.entries(attrs || {})) {
      if (v === false || v == null) continue;
      if (k === 'class') el.className = v;
      else if (k.startsWith('on')) el.addEventListener(k.slice(2), v);
      else if (['checked', 'disabled', 'value', 'open', 'selected'].includes(k)) el[k] = v;
      else el.setAttribute(k, v === true ? '' : v);
    }
    for (const kid of kids.flat(Infinity)) {
      if (kid == null || kid === false) continue;
      el.append(kid.nodeType ? kid : document.createTextNode(String(kid)));
    }
    return el;
  }

  async function api(path, body) {
    const opts = body === undefined
      ? {}
      : { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) };
    const res = await fetch('/api/' + path, opts);
    let data = null;
    try { data = await res.json(); } catch (_) { /* non-JSON error body */ }
    if (!res.ok) throw new Error((data && data.error) || `Request failed (${res.status})`);
    return data;
  }

  let toastTimer = null;
  function toast(message) {
    const el = $('#toast');
    el.textContent = message;
    el.classList.add('show');
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => el.classList.remove('show'), 2600);
  }

  async function copy(text) {
    try {
      await navigator.clipboard.writeText(text);
      toast('Copied');
    } catch (_) {
      toast('Could not copy - select the text instead');
    }
  }

  function fmtDuration(sec) {
    sec = Math.max(0, Math.round(sec));
    const hr = Math.floor(sec / 3600), m = Math.floor((sec % 3600) / 60), s = sec % 60;
    const pad = (n) => String(n).padStart(2, '0');
    if (hr) return `${hr}h ${pad(m)}m ${pad(s)}s`;
    if (m) return `${m}m ${pad(s)}s`;
    return `${s}s`;
  }

  function fmtBytes(n) {
    if (n >= 1 << 30) return (n / (1 << 30)).toFixed(1) + ' GiB';
    if (n >= 1 << 20) return (n / (1 << 20)).toFixed(1) + ' MiB';
    if (n >= 1 << 10) return (n / (1 << 10)).toFixed(1) + ' KiB';
    return n + ' B';
  }

  const riskLabel = { caution: 'Caution', risky: 'Risky' };
  const riskPill = (risk) => (riskLabel[risk] ? h('span', { class: 'pill ' + risk }, riskLabel[risk]) : null);

  // -------------------------------------------------------------------- state
  //
  // The two platforms share this page but almost nothing else: different
  // catalogs, different tweak ids, different config language. So the page
  // state is stored per platform, and switching between them swaps the whole
  // selection rather than trying to carry anything across. A `preempt` tweak
  // means nothing on Darwin, and silently dropping it would look like a bug.
  const STORE = 'kertweaker.v1';
  const PLATFORM_STORE = 'kertweaker.platform';
  const S = {
    platform: 'linux',
    platforms: null,
    machine: '',
    system: null,
    catalog: null,
    releases: null,
    trees: [],
    saved: [],
    view: 'start',
    search: '',
    selections: {},
    extra: '',
    software: [],
    packages: '',
    name: '',
    loaded: null,
    source: { mode: 'download', version: '', path: '' },
    base: { mode: '', path: '', text: '' },
    build: { jobs: 0, output: '', llvm: false, clean: false, apply: false },
    acceptRisk: false,
    preview: null,
    previewError: null,
    job: null,
    jobId: null,
  };

  const storeKey = () => (S.platform === 'linux' ? STORE : `${STORE}.${S.platform}`);

  function persist() {
    try {
      localStorage.setItem(storeKey(), JSON.stringify({
        selections: S.selections, extra: S.extra, source: S.source, base: S.base, build: S.build,
        software: S.software, packages: S.packages, name: S.name, machine: S.machine,
      }));
      localStorage.setItem(PLATFORM_STORE, S.platform);
    } catch (_) { /* private mode: state just lasts for this tab */ }
  }

  function restore() {
    try {
      const want = localStorage.getItem(PLATFORM_STORE);
      if (want === 'linux' || want === 'darwin') S.platform = want;
    } catch (_) { /* no storage: start on Linux */ }
    resetState();
    try {
      const saved = JSON.parse(localStorage.getItem(storeKey()) || 'null');
      if (!saved) return;
      for (const key of ['selections', 'source', 'base', 'build']) {
        if (saved[key] && typeof saved[key] === 'object') Object.assign(S[key], saved[key]);
      }
      if (typeof saved.extra === 'string') S.extra = saved.extra;
      if (Array.isArray(saved.software)) S.software = saved.software.filter((x) => typeof x === 'string');
      if (typeof saved.packages === 'string') S.packages = saved.packages;
      if (typeof saved.name === 'string') S.name = saved.name;
      if (typeof saved.machine === 'string') S.machine = saved.machine;
    } catch (_) { /* corrupt entry: start clean */ }
  }

  /** Everything that belongs to one platform, back to empty. */
  function resetState() {
    S.selections = {};
    S.extra = '';
    S.software = [];
    S.packages = '';
    S.name = '';
    S.machine = '';
    S.loaded = null;
    S.preview = null;
    S.previewError = null;
    S.acceptRisk = false;
    S.releases = null;
    S.trees = [];
    S.source = { mode: 'download', version: '', path: '' };
    S.base = { mode: '', path: '', text: '' };
    S.build = { jobs: 0, output: '', llvm: false, clean: false, apply: false };
  }

  const isDarwin = () => S.platform === 'darwin';
  /** A GET path with the current platform on it. */
  const pq = (path) => path + (path.includes('?') ? '&' : '?') + 'platform=' + encodeURIComponent(S.platform);

  const tweakById = (id) => S.catalog.tweaks.find((t) => t.id === id);
  // Software rides along with a Linux kernel only, so the Darwin catalog has
  // no `software` at all.
  const appById = (id) => (S.catalog.software || []).find((a) => a.id === id);
  const packageList = () => S.packages.split(/[\s,]+/).filter(Boolean);

  /** Who is responsible for a config line: a tweak, an app, or the user's own lines. */
  function originName(id) {
    if (id === 'extra_options') return 'Extra options';
    if (id && id.startsWith('app:')) return (appById(id.slice(4)) || {}).title || id.slice(4);
    return (tweakById(id) || {}).title || id;
  }

  /** Everything the page knows about the kernel being put together. */
  const recipePayload = () => ({
    platform: S.platform,
    selections: S.selections, extra: S.extra, base: S.base, source: S.source,
    software: S.software, packages: packageList(),
    machine: S.machine,
  });
  const isFree = (t) => t.kind === 'text' || t.kind === 'number';

  function isChanged(t) {
    const v = S.selections[t.id];
    return v != null && v !== '' && v !== 'keep';
  }
  const changedTweaks = () => S.catalog.tweaks.filter(isChanged);

  /** Drop anything the catalog no longer knows, e.g. after an upgrade. */
  function sanitizeSelections(sel) {
    const out = {};
    for (const [id, value] of Object.entries(sel || {})) {
      const t = tweakById(id);
      if (!t || typeof value !== 'string') continue;
      if (isFree(t) || t.options.some((o) => o.id === value)) out[id] = value;
    }
    return out;
  }

  function overallRisk() {
    let worst = 'safe';
    const rank = { safe: 0, caution: 1, risky: 2 };
    for (const t of changedTweaks()) {
      if (isFree(t)) continue;
      const o = t.options.find((x) => x.id === S.selections[t.id]);
      if (o && rank[o.risk] > rank[worst]) worst = o.risk;
    }
    return worst;
  }

  function setSelection(id, value) {
    if (value == null || value === '' || value === 'keep') delete S.selections[id];
    else S.selections[id] = value;
    S.acceptRisk = false;
    persist();
    schedulePreview();
  }

  function toggleApp(id, on) {
    S.software = S.software.filter((x) => x !== id);
    if (on) S.software.push(id);
    persist();
    schedulePreview();
  }

  /** Load a parsed .kernel file (from the server) into the page. */
  async function applyRecipe(r) {
    // A .kernel file names its own platform. Loading a Darwin recipe while the
    // page is on Linux has to switch first, or every tweak in it would be
    // dropped as unknown.
    if (r.platform && r.platform !== S.platform) {
      await loadPlatform(r.platform);
    }
    S.selections = sanitizeSelections(r.selections);
    S.extra = r.extra || '';
    S.software = (r.software || []).filter((id) => appById(id));
    S.packages = (r.packages || []).join(' ');
    S.name = r.name || '';
    S.base = { mode: r.base.mode, path: '', text: r.base.text || '' };
    if (S.base.mode === 'running' && !S.system.running_config) S.base.mode = 'defconfig';
    if (r.kernel_version) S.source = { mode: 'download', version: r.kernel_version, path: S.source.path };
    if (r.machine) S.machine = r.machine;
    if (r.output) S.build.output = r.output;
    S.build.llvm = !!r.llvm;
    S.acceptRisk = false;
    S.loaded = { name: r.name, summary: r.summary || [], warnings: r.warnings || [] };
    persist();
    schedulePreview(0);
  }

  async function openKernelFile(file) {
    try {
      if (file.size > 4 * 1024 * 1024) throw new Error('That file is too large to be a .kernel file.');
      const r = await api('kernelfile/import', { text: await file.text() });
      await applyRecipe(r);
      S.view = 'start';
      render();
      window.scrollTo({ top: 0 });
      toast(`Loaded "${r.name}"`);
    } catch (e) {
      toast(e.message);
    }
  }

  async function saveKernelFile(name, embed) {
    try {
      const res = await api('kernelfile/export', {
        ...recipePayload(), name: name || 'my-kernel', embed,
        output: S.build.output, llvm: S.build.llvm,
      });
      const url = URL.createObjectURL(new Blob([res.text], { type: 'application/json' }));
      const a = h('a', { href: url, download: res.filename });
      document.body.append(a);
      a.click();
      a.remove();
      setTimeout(() => URL.revokeObjectURL(url), 1000);
      toast(`Saved ${res.filename}` + (res.embedded ? ' with its full config' : ''));
    } catch (e) {
      toast(e.message);
    }
  }

  function go(view) {
    S.view = view;
    S.search = '';
    $('#search').value = '';
    render();
    window.scrollTo({ top: 0 });
    $('#main').focus({ preventScroll: true });
    if (view === 'review') schedulePreview(0);
  }

  // ------------------------------------------------------------------ preview
  let previewTimer = null;
  let previewSeq = 0;
  function schedulePreview(delay = 300) {
    clearTimeout(previewTimer);
    previewTimer = setTimeout(async () => {
      const seq = ++previewSeq;
      try {
        const p = await api('preview', recipePayload());
        if (seq !== previewSeq) return; // a newer request superseded this one
        S.preview = p;
        S.previewError = null;
      } catch (e) {
        if (seq !== previewSeq) return;
        S.previewError = e.message;
      }
      if (S.view === 'review') renderMain();
    }, delay);
  }

  // ----------------------------------------------------------------- platform
  /** Fetch one platform's machine facts and catalog, and make it current. */
  async function loadPlatform(platform) {
    const previous = S.platform;
    S.platform = platform;
    try {
      const [system, catalog] = await Promise.all([api(pq('system')), api(pq('catalog'))]);
      S.system = system;
      S.catalog = catalog;
    } catch (e) {
      S.platform = previous;
      throw e;
    }
    S.view = 'start';
    S.search = '';
    S.jobId = null;
    S.job = null;
    resetState();
    try {
      const saved = JSON.parse(localStorage.getItem(storeKey()) || 'null');
      if (saved) {
        for (const key of ['selections', 'source', 'base', 'build']) {
          if (saved[key] && typeof saved[key] === 'object') Object.assign(S[key], saved[key]);
        }
        if (typeof saved.extra === 'string') S.extra = saved.extra;
        if (Array.isArray(saved.software)) S.software = saved.software;
        if (typeof saved.packages === 'string') S.packages = saved.packages;
        if (typeof saved.name === 'string') S.name = saved.name;
        if (typeof saved.machine === 'string') S.machine = saved.machine;
      }
    } catch (_) { /* corrupt entry: start clean */ }
    applyDefaults();
    persist();
    loadSources();
    return S.platform;
  }

  async function switchPlatform(platform) {
    if (platform === S.platform) return;
    try {
      await loadPlatform(platform);
      renderChip();
      renderPlatformSwitch();
      render();
      window.scrollTo({ top: 0 });
    } catch (e) {
      renderPlatformSwitch();
      toast(e.message);
    }
  }

  function renderPlatformSwitch() {
    const host = $('#platform-switch');
    if (!host || !S.platforms) return;
    host.replaceChildren(...S.platforms.platforms.map((p) =>
      h('button', {
        class: 'plat' + (p.id === S.platform ? ' active' : ''),
        'aria-pressed': p.id === S.platform ? 'true' : 'false',
        title: p.host
          ? `${p.label}: this machine, so its kernel can be built here`
          : `${p.label}: not this machine, so you can edit a recipe but not build it`,
        onclick: () => switchPlatform(p.id),
      }, p.label, p.host ? h('span', { class: 'dot-host' }, '') : null)));
  }

  // ------------------------------------------------------------------- chrome
  function renderChip() {
    const s = S.system;
    $('#machine-chip').textContent = isDarwin()
      ? `${s.distro} · XNU ${s.running_kernel} · ${s.cpu.model} · ${s.cpu.threads} threads · ${s.memory_gib} GiB RAM`
      : `${s.distro} · Linux ${s.running_kernel} · ${s.cpu.model} · ${s.cpu.threads} threads · ${s.memory_gib} GiB RAM`;
  }

  function renderNav() {
    const item = (view, label, extra) =>
      h('button', {
        class: 'nav-item' + (S.view === view && !S.search ? ' active' : ''),
        'aria-current': S.view === view && !S.search ? 'page' : null,
        onclick: () => go(view),
      }, h('span', {}, label), extra);

    const kids = [h('div', { class: 'nav-label' }, 'Setup'), item('start', 'Start')];
    kids.push(h('div', { class: 'nav-label' }, 'Tweaks'));
    for (const g of S.catalog.groups) {
      const n = S.catalog.tweaks.filter((t) => t.group === g.id && isChanged(t)).length;
      kids.push(item(g.id, g.title, n ? h('span', { class: 'badge' }, n) : null));
    }
    if (!isDarwin()) {
      kids.push(h('div', { class: 'nav-label' }, 'Software'));
      const extras = S.software.length + packageList().length;
      kids.push(item('software', 'Apps & packages', extras ? h('span', { class: 'badge' }, extras) : null));
    }
    kids.push(h('div', { class: 'nav-label' }, 'Finish'));
    kids.push(item('review', 'Review & build'));
    if (S.job) {
      const running = S.job.status === 'running';
      kids.push(item('build', running ? 'Build in progress' : 'Last build',
        h('span', { class: 'dot' + (running ? ' pulse' : '') })));
    }
    $('#nav').replaceChildren(...kids);
  }

  function renderSummary() {
    const changed = changedTweaks();
    const risk = overallRisk();
    const list = changed.map((t) => {
      const value = S.selections[t.id];
      const label = isFree(t) ? value : (t.options.find((o) => o.id === value) || {}).label;
      return h('li', {},
        h('span', { class: 't' }, t.title),
        h('button', {
          class: 'x', title: 'Reset ' + t.title, 'aria-label': 'Reset ' + t.title,
          onclick: () => { setSelection(t.id, null); render(); },
        }, '×'),
        h('span', { class: 'o' }, label));
    });

    for (const id of S.software) {
      const a = appById(id);
      if (!a) continue;
      list.push(h('li', {},
        h('span', { class: 't' }, 'Software'),
        h('button', {
          class: 'x', title: 'Remove ' + a.title, 'aria-label': 'Remove ' + a.title,
          onclick: () => { toggleApp(id, false); render(); },
        }, '×'),
        h('span', { class: 'o' }, a.title)));
    }
    const pkgs = packageList();
    if (pkgs.length) {
      list.push(h('li', {},
        h('span', { class: 't' }, 'Packages'),
        h('button', {
          class: 'x', title: 'Remove packages', 'aria-label': 'Remove packages',
          onclick: () => { S.packages = ''; persist(); schedulePreview(); render(); },
        }, '×'),
        h('span', { class: 'o' }, pkgs.join(', '))));
    }
    const apps = S.software.length + pkgs.length;

    $('#summary').replaceChildren(h('div', { class: 'card' },
      h('h2', {}, 'Your kernel'),
      list.length
        ? [
            h('div', { class: 'totals' },
              changed.length
                ? h('span', { class: 'pill accent' }, `${changed.length} tweak${changed.length === 1 ? '' : 's'}`)
                : null,
              apps ? h('span', { class: 'pill accent' }, `${apps} app${apps === 1 ? '' : 's'}`) : null,
              riskPill(risk)),
            h('ul', { class: 'change-list' }, list),
          ]
        : h('p', { class: 'empty' }, 'Nothing changed yet. Pick a profile on the Start page, flip a tweak, or open a .kernel file.'),
      h('div', { class: 'actions' },
        h('button', { class: 'btn primary', onclick: () => go('review') }, 'Review & build'),
        list.length ? h('button', {
          class: 'btn ghost',
          onclick: () => {
            S.selections = {}; S.software = []; S.packages = ''; S.acceptRisk = false;
            persist(); schedulePreview(); render();
          },
        }, 'Clear all') : null)));
    // Spacing for the action row lives in CSS; mark it for the stylesheet.
    $('#summary').querySelector('.actions').classList.add('summary-actions');
  }

  // --------------------------------------------------------------- tweak card
  function optionRow(t, o, current) {
    const selected = current === o.id;
    const sets = Object.entries(o.sets);
    return h('label', { class: 'option' + (selected ? ' selected' : '') },
      h('input', {
        type: 'radio', name: 'tweak-' + t.id, checked: selected,
        onchange: () => { setSelection(t.id, o.id); render(); },
      }),
      h('span', { class: 'label' }, o.label, ' ', riskPill(o.risk)),
      o.description ? h('span', { class: 'sub' }, o.description) : null,
      selected && o.note ? h('span', { class: 'note ' + o.risk }, o.note) : null,
      selected && sets.length
        ? h('span', { class: 'symbols' }, sets.map(([sym, val]) =>
            h('span', { class: 'sym' + (val == null ? ' off' : '') },
              val == null ? sym : `${sym}=${val}`)))
        : null);
  }

  function tweakCard(t) {
    const current = S.selections[t.id] || 'keep';
    const body = [];
    if (isFree(t)) {
      body.push(h('div', { class: 'options' },
        h('label', { class: 'field' },
          h('span', {}, 'Writes ', h('code', {}, t.symbol), '. Leave empty to keep the base value.'),
          h('input', {
            type: t.kind === 'number' ? 'number' : 'text',
            min: t.kind === 'number' ? 1 : null,
            placeholder: t.placeholder,
            value: S.selections[t.id] || '',
            // Update state on every keystroke, but only redraw the chrome so
            // the field keeps focus while typing.
            oninput: (e) => { setSelection(t.id, e.target.value.trim()); renderNav(); renderSummary(); },
            onchange: () => render(),
          }))));
    } else {
      body.push(h('div', { class: 'options', role: 'radiogroup', 'aria-label': t.title },
        t.options.map((o) => optionRow(t, o, current))));
    }
    return h('section', { class: 'card' + (isChanged(t) ? ' changed' : ''), id: 'tweak-' + t.id },
      h('div', { class: 'card-head' }, h('h3', {}, t.title), riskPill(t.risk)),
      h('p', { class: 'desc' }, t.description,
        t.docs ? [' ', h('a', { href: t.docs, target: '_blank', rel: 'noopener noreferrer' }, 'Kernel docs')] : null),
      body);
  }

  // -------------------------------------------------------------------- views
  function viewStart() {
    const s = S.system;
    const fact = (k, v) => h('div', { class: 'fact' }, h('div', { class: 'k' }, k), h('div', { class: 'v' }, v));
    const pk = s.packages;

    const facts = isDarwin()
      ? [
          fact('macOS', s.distro + (s.os_build ? ` (${s.os_build})` : '')),
          fact('Running kernel', s.running_kernel),
          fact('Built from', s.xnu_tag || 'unknown'),
          fact('Processor', `${s.cpu.model} (${s.cpu.threads} threads)`),
          fact('Memory', `${s.memory_gib} GiB`),
          fact('Free disk for builds', `${s.free_disk_gib} GiB`),
          fact('Architecture', s.arch),
          fact('Machine config', s.machine_config || 'unknown'),
          fact('System Integrity Protection', s.sip == null ? 'unknown' : s.sip ? 'on' : 'off'),
          fact('Current boot-args', s.boot_args || '(none set)'),
        ]
      : [
          fact('Distribution', s.distro),
          fact('Running kernel', s.running_kernel),
          fact('Processor', `${s.cpu.model} (${s.cpu.threads} threads)`),
          fact('Memory', `${s.memory_gib} GiB`),
          fact('Free disk for builds', `${s.free_disk_gib} GiB`),
          fact('Compiler', s.gcc_version ? `gcc ${s.gcc_version}` : 'gcc not found'),
          fact('Architecture', s.arch),
          fact('Secure Boot', s.secure_boot == null ? 'unknown' : s.secure_boot ? 'on' : 'off'),
        ];
    // What a person can actually change on this Mac, and when it lands. The
    // three mechanisms behave so differently that leaving it implicit would be
    // the main way to be surprised here.
    const scopeCard = isDarwin() && s.scopes
      ? h('section', { class: 'card stack' },
          h('h2', {}, 'What you can change, and when it takes effect'),
          h('div', { class: 'table-wrap' }, h('table', {},
            h('thead', {}, h('tr', {}, h('th', {}, 'Kind'), h('th', {}, 'Takes effect'), h('th', {}, 'Right now'))),
            h('tbody', {}, s.scopes.map((sc) =>
              h('tr', {},
                h('td', {}, sc.label),
                h('td', {}, sc.when),
                h('td', {},
                  sc.id === 'sysctl' ? (s.sysctl_blocker || 'yes')
                    : sc.id === 'bootarg' ? (s.boot_args_blocker || 'yes')
                    : 'needs an XNU source tree and Xcode')))))))
      : null;

    const machine = h('section', { class: 'card stack' },
      h('h2', {}, 'Your machine'),
      h('div', { class: 'facts' }, facts),
      s.warnings.map((w) => h('div', { class: 'notice ' + w.level },
        h('span', { class: 'tag' }, w.level === 'error' ? 'Blocked' : 'Heads up'), h('span', {}, w.text))),
      pk.missing_required.length && pk.install_command
        ? h('div', { class: 'stack' },
            h('span', {}, 'Install the missing build tools with:'),
            h('div', { class: 'cmd-row' },
              h('code', {}, pk.install_command),
              h('button', { class: 'btn small', onclick: () => copy(pk.install_command) }, 'Copy')))
        : null,
      !pk.missing_required.length
        ? h('div', { class: 'notice good' }, h('span', { class: 'tag' }, 'Ready'),
            h('span', {},
              isDarwin()
                ? 'Every tool an XNU build needs is installed. Runtime tweaks need none of them.'
                : 'Every required build tool is installed.',
              pk.missing_optional.length ? ` Optional and not installed: ${pk.missing_optional.join(', ')}.` : ''))
        : null);

    // ------------------------------------------------------------- profiles
    const sameAs = (sel) => {
      const a = Object.entries(S.selections), b = Object.entries(sel);
      return a.length === b.length && b.every(([k, v]) => S.selections[k] === v);
    };
    const applyProfile = (title, sel, extra) => {
      S.selections = sanitizeSelections(sel);
      if (extra !== undefined) S.extra = extra;
      S.acceptRisk = false;
      persist();
      schedulePreview();
      render();
      toast(`Applied "${title}" - ${Object.keys(S.selections).length} tweaks set`);
    };
    const profiles = h('section', { class: 'stack' },
      h('div', { class: 'section-head' },
        h('span', { class: 'step' }, 'Step 1'),
        h('h2', {}, 'Pick a starting profile'),
        h('p', { class: 'lede' }, 'A profile is just a set of tweaks. Apply one, then adjust anything you like - or skip this and start from nothing.')),
      h('div', { class: 'grid' }, S.catalog.profiles.map((p) =>
        h('button', {
          class: 'profile' + (sameAs(p.selections) ? ' active' : ''),
          onclick: () => applyProfile(p.title, p.selections),
        },
          h('span', { class: 'row' },
            h('h3', {}, p.title),
            s.suggested_profile === p.id ? h('span', { class: 'pill accent' }, 'Suggested') : null),
          h('span', { class: 'what' }, p.description),
          h('span', { class: 'who' }, p.recommended_for)))),
      S.saved.length
        ? h('div', { class: 'stack' },
            h('h3', {}, 'Your saved tweak sets'),
            h('div', { class: 'chips' }, S.saved.map((p) =>
              h('span', { class: 'chip' },
                h('span', {
                  onclick: () => {
                    S.software = (p.software || []).filter((id) => appById(id));
                    S.packages = (p.packages || []).join(' ');
                    S.name = p.name;
                    applyProfile(p.name, p.selections, p.extra || '');
                  },
                }, p.name),
                ' ',
                h('button', {
                  class: 'x', title: 'Delete ' + p.name, 'aria-label': 'Delete ' + p.name,
                  onclick: async () => {
                    await api('saved/delete', { name: p.name });
                    S.saved = await api('saved');
                    render();
                  },
                }, '×')))))
        : null);

    // --------------------------------------------------------------- source
    const rel = S.releases;
    const radio = (group, value, current, onpick, label, sub, extra, disabled) =>
      h('label', { class: 'option' + (current === value ? ' selected' : '') },
        h('input', { type: 'radio', name: group, checked: current === value, disabled, onchange: onpick }),
        h('span', { class: 'label' }, label),
        sub ? h('span', { class: 'sub' }, sub) : null,
        current === value && extra ? h('span', { class: 'sub' }, extra) : null);

    const setSource = (patch) => { Object.assign(S.source, patch); persist(); schedulePreview(); };
    const source = h('section', { class: 'card' },
      h('span', { class: 'step' }, 'Step 2'),
      h('h2', {}, isDarwin() ? 'XNU source (only needed for build options)' : 'Kernel source'),
      isDarwin()
        ? h('p', { class: 'desc' },
            'A recipe of nothing but sysctls and boot-args needs no source at all. Pick one only if you selected XNU build options.')
        : null,
      h('div', { class: 'options' },
        radio('source', 'download', S.source.mode, () => { setSource({ mode: 'download' }); render(); },
          isDarwin() ? 'Download from apple-oss-distributions' : 'Download from kernel.org',
          isDarwin()
            ? 'Apple publishes XNU per OS release. Fetched once and cached.'
            : 'Fetched once and cached. About 150 MB to download, 1.5 GB unpacked.',
          rel
            ? h('span', { class: 'stack' },
                h('select', {
                  'aria-label': 'Kernel version',
                  onchange: (e) => setSource({ version: e.target.value }),
                }, rel.releases.map((r) =>
                  h('option', { value: r.version, selected: r.version === S.source.version },
                    [r.version, r.moniker ? ` - ${r.moniker}` : '',
                      r.version === rel.latest_stable ? ' (latest stable)' : '',
                      r.eol ? ' (end of life)' : ''].join('')))),
                rel.online === false
                  ? h('span', { class: 'note' }, 'Could not reach kernel.org, so this is a built-in list. Check your connection before building.')
                  : null)
            : 'Loading versions...'),
        radio('source', 'local', S.source.mode, () => { setSource({ mode: 'local' }); render(); },
          'Use a source tree already on this machine',
          isDarwin()
            ? 'An XNU checkout or an unpacked archive. kertweaker edits its config/MASTER and keeps the originals alongside.'
            : 'A git checkout or an unpacked tarball.',
          h('span', { class: 'stack' },
            h('input', {
              type: 'text', placeholder: isDarwin() ? '~/src/xnu' : '~/src/linux',
              value: S.source.path, 'aria-label': 'Path to kernel tree',
              oninput: (e) => setSource({ path: e.target.value }),
            }),
            S.trees.length
              ? h('span', { class: 'chips' }, S.trees.map((t) =>
                  h('button', { class: 'chip', onclick: () => { setSource({ path: t.path }); render(); } },
                    `${isDarwin() ? 'XNU' : 'Linux'} ${t.version || '?'} - ${t.path}`)))
              : null)),
        isDarwin() && S.source.mode !== 'none'
          ? h('label', { class: 'field' },
              h('span', {}, 'Machine config (the SoC to build for)',
                h('span', { class: 'sub' },
                  'Intel builds use `none`. An arm64 build needs a real SoC, such as t8103 or t6000 - kertweaker cannot guess it from the model name.')),
              h('input', {
                type: 'text', placeholder: s.machine_config || (s.arch === 'arm64' ? 't8103' : 'none'),
                value: S.machine, 'aria-label': 'Machine config',
                oninput: (e) => { S.machine = e.target.value.trim(); persist(); schedulePreview(); },
              }))
          : null));

    // ----------------------------------------------------------------- base
    const setBase = (patch) => { Object.assign(S.base, patch); persist(); schedulePreview(); };
    const pickBase = (mode) => () => { setBase({ mode }); render(); };
    const base = isDarwin()
      ? h('section', { class: 'card' },
          h('span', { class: 'step' }, 'Step 3'),
          h('h2', {}, 'What to compare against'),
          h('p', { class: 'desc' },
            'Your changes are shown as a difference from this, so you can see what is actually new. It does not change what gets applied.'),
          h('div', { class: 'options' },
            radio('base', 'running', S.base.mode, pickBase('running'),
              'This machine, as it is now',
              s.on_host
                ? `Read from sysctl and nvram (${s.sysctl_count} sysctls).`
                : 'Not available: this is not a Mac, so there is nothing to read.',
              null, !s.on_host),
            radio('base', 'defconfig', S.base.mode, pickBase('defconfig'),
              "The XNU tree's own options",
              'config/MASTER as Apple ships it. Needs a source tree above.'),
            radio('base', 'file', S.base.mode, pickBase('file'),
              'A saved snapshot', 'A tunables file written by kertweaker earlier.',
              h('input', {
                type: 'text', placeholder: '~/mac-before.tunables', value: S.base.path,
                'aria-label': 'Path to a snapshot', oninput: (e) => setBase({ path: e.target.value }),
              })),
            radio('base', 'text', S.base.mode, pickBase('text'),
              'Paste a snapshot', null,
              h('textarea', {
                placeholder: 'sysctl:kern.maxfiles=49152', 'aria-label': 'Pasted snapshot',
                oninput: (e) => setBase({ text: e.target.value }),
              }, S.base.text))))
      : h('section', { class: 'card' },
          h('span', { class: 'step' }, 'Step 3'),
          h('h2', {}, 'Starting config'),
          h('p', { class: 'desc' }, 'Your tweaks are applied on top of this. Starting from the running kernel keeps every driver this machine already uses.'),
          h('div', { class: 'options' },
            radio('base', 'running', S.base.mode, pickBase('running'),
              "This machine's running kernel",
              s.running_config
                ? `Read from ${s.running_config}. The safest starting point.`
                : 'Not available: this system does not expose its kernel config.',
              null, !s.running_config),
            radio('base', 'defconfig', S.base.mode, pickBase('defconfig'),
              'Kernel defaults (defconfig)',
              'Small and generic. Quick to build, but may lack drivers for your hardware.'),
            S.source.mode === 'local'
              ? radio('base', 'tree', S.base.mode, pickBase('tree'),
                  "The tree's existing .config", 'Continue from whatever is already configured there.')
              : null,
            radio('base', 'file', S.base.mode, pickBase('file'),
              'A config file', 'For example a distro config from /boot.',
              h('input', {
                type: 'text', placeholder: '/boot/config-6.8.0-45-generic', value: S.base.path,
                'aria-label': 'Path to config file', oninput: (e) => setBase({ path: e.target.value }),
              })),
            radio('base', 'text', S.base.mode, pickBase('text'),
              'Paste a config', null,
              h('textarea', {
                placeholder: 'CONFIG_...', 'aria-label': 'Pasted config',
                oninput: (e) => setBase({ text: e.target.value }),
              }, S.base.text))));

    const picker = h('input', {
      type: 'file', accept: '.kernel,application/json', hidden: true, 'aria-label': 'Choose a .kernel file',
      onchange: (e) => { if (e.target.files[0]) openKernelFile(e.target.files[0]); e.target.value = ''; },
    });
    const loaded = S.loaded
      ? h('section', { class: 'card stack loaded' },
          h('div', { class: 'card-head' },
            h('h2', {}, `Loaded from a .kernel file: ${S.loaded.name}`),
            h('button', { class: 'btn small ghost', onclick: () => { S.loaded = null; renderMain(); } }, 'Dismiss')),
          h('p', { class: 'desc' }, 'Everything below is filled in from the file. Nothing has been built or installed - look it over, then go to Review & build.'),
          h('pre', { class: 'fragment' }, S.loaded.summary.join('\n')),
          S.loaded.warnings.map((w) => h('div', { class: 'notice caution' },
            h('span', { class: 'tag' }, 'Skipped'), h('span', {}, w))))
      : null;

    const notThisMachine = isDarwin() && !s.on_host
      ? h('div', { class: 'notice caution' }, h('span', { class: 'tag' }, 'Heads up'),
          h('span', {},
            `This is ${S.platforms ? (S.platforms.platforms.find((x) => x.host) || {}).label : 'another platform'}, not a Mac. `,
            'You can put a Darwin recipe together here and save it as a .kernel file to use on a Mac, but nothing can be read from or applied to a running kernel, and XNU cannot be built.'))
      : null;

    return [
      h('div', { class: 'section-head' },
        h('h1', {}, isDarwin() ? 'Tune this Mac, or build XNU' : 'Build a kernel for this machine'),
        h('p', { class: 'lede' }, isDarwin()
          ? 'Choose what you want in plain terms, see exactly which sysctls, boot-args or XNU options that changes, then apply it. Nothing is changed unless you ask, and no kernel is ever installed for you.'
          : 'Choose what you want in plain terms, see exactly which CONFIG_ options that changes, then build it. Nothing is installed unless you ask.'),
        h('div', { class: 'actions head-actions' },
          h('button', { class: 'btn', onclick: () => picker.click() }, 'Open a .kernel file'), picker,
          h('span', { class: 'empty' }, isDarwin()
            ? 'A .kernel file is a saved recipe: its tweaks and settings. It records which platform it is for.'
            : 'A .kernel file is a saved kernel: its tweaks, software and settings.'))),
      notThisMachine, loaded, machine, scopeCard, profiles, source, base,
      h('div', { class: 'actions' },
        h('button', { class: 'btn primary', onclick: () => go(S.catalog.groups[0].id) }, 'Start tweaking'),
        h('button', { class: 'btn', onclick: () => go('review') }, 'Skip to review')),
    ];
  }

  function viewGroup(group) {
    const idx = S.catalog.groups.indexOf(group);
    const next = S.catalog.groups[idx + 1];
    return [
      h('div', { class: 'section-head' }, h('h1', {}, group.title), h('p', { class: 'lede' }, group.blurb)),
      S.catalog.tweaks.filter((t) => t.group === group.id).map(tweakCard),
      h('div', { class: 'actions' },
        next
          ? h('button', { class: 'btn primary', onclick: () => go(next.id) }, `Next: ${next.title}`)
          : h('button', { class: 'btn primary', onclick: () => go('software') }, 'Next: Apps & packages')),
    ];
  }

  /** The install plan for the chosen software: commands to copy, and caveats. */
  function softwareCard(plan, built) {
    return h('section', { class: 'card stack' },
      h('h2', {}, built ? 'Install your software' : 'Software to install'),
      h('p', { class: 'desc' }, built
        ? 'Once you are running the new kernel, these install the software you picked. kertweaker does not run them for you.'
        : 'Apps are not part of a kernel, so they are installed alongside it. After the build you get these commands to run yourself.'),
      plan.commands.map((cmd) => h('div', { class: 'cmd-row' }, h('code', {}, cmd),
        h('button', { class: 'btn small', onclick: () => copy(cmd) }, 'Copy'))),
      plan.notes.map((n) => h('div', { class: 'notice caution' }, h('span', { class: 'tag' }, 'Note'), h('span', {}, n))),
      !plan.commands.length && !plan.notes.length
        ? h('p', { class: 'empty' }, 'Nothing to install.') : null);
  }

  function viewSoftware() {
    const s = S.system;
    const card = (a) => {
      const on = S.software.includes(a.id);
      const sets = Object.entries(a.kernel);
      const how = a.packages.length ? a.packages.join(' ')
        : a.flatpak ? `Flatpak ${a.flatpak}`
        : a.script ? `a script from ${a.script_host}` : 'no package known for this distribution';
      const scripted = !a.packages.length && !a.flatpak && a.script;
      return h('label', { class: 'card app' + (on ? ' changed' : '') },
        h('input', { type: 'checkbox', checked: on, onchange: (e) => { toggleApp(a.id, e.target.checked); render(); } }),
        h('div', { class: 'app-body' },
          h('h3', {}, a.title),
          h('p', { class: 'desc' }, a.description),
          h('p', { class: 'meta' },
            sets.length ? `Turns on ${sets.length} kernel option${sets.length === 1 ? '' : 's'}` : 'No kernel changes needed',
            ' · installs ', h('code', {}, how)),
          on && a.note ? h('p', { class: 'note' }, a.note) : null,
          scripted
            ? h('p', { class: 'note' }, `Installs by running a script from ${a.script_host}. kertweaker has not checked that script and never runs it: you get the commands, and can read the script first.`)
            : null,
          sets.length
            ? h('details', { onclick: (e) => e.stopPropagation() },
                h('summary', {}, `Show the ${sets.length} kernel option${sets.length === 1 ? '' : 's'}`),
                h('span', { class: 'symbols' }, sets.map(([sym, val]) =>
                  h('span', { class: 'sym' }, `${sym}=${val}`))))
            : null));
    };
    return [
      h('div', { class: 'section-head' },
        h('h1', {}, 'Apps & packages'),
        h('p', { class: 'lede' }, 'Apps live on top of a kernel - they cannot be compiled into one. What kertweaker can do is make sure your kernel has the features each app needs, and carry the list in your .kernel file so everything gets installed together.')),
      h('div', { class: 'app-list' }, S.catalog.software.map(card)),
      h('section', { class: 'card stack' },
        h('h2', {}, 'Other packages'),
        h('p', { class: 'desc' }, `Anything else from your distribution's repositories${s.packages.install_prefix ? ` (installed with "${s.packages.install_prefix.replace('sudo ', '')}")` : ''}. Separate names with spaces. These do not change the kernel.`),
        h('input', {
          type: 'text', placeholder: 'htop vim git', value: S.packages, 'aria-label': 'Other packages',
          oninput: (e) => { S.packages = e.target.value; persist(); schedulePreview(600); renderNav(); renderSummary(); },
        })),
      h('div', { class: 'actions' },
        h('button', { class: 'btn primary', onclick: () => go('review') }, 'Review & build')),
    ];
  }

  function viewSearch() {
    const q = S.search.toLowerCase();
    const hits = S.catalog.tweaks.filter((t) =>
      [t.title, t.description, t.symbol, ...t.tags,
        ...t.options.flatMap((o) => [o.label, o.description, ...Object.keys(o.sets)])]
        .join(' ').toLowerCase().includes(q));
    return [
      h('div', { class: 'section-head' },
        h('h1', {}, `Search: ${S.search}`),
        h('p', { class: 'lede' }, hits.length
          ? `${hits.length} tweak${hits.length === 1 ? '' : 's'} match.`
          : 'No tweak matches. For a symbol that is not in the catalog, add it under "Extra options" on the Review page.')),
      hits.map(tweakCard),
    ];
  }

  function viewReview() {
    const s = S.system;
    const p = S.preview;
    const risk = overallRisk();
    const out = [
      h('div', { class: 'section-head' },
        h('h1', {}, isDarwin() ? 'Review & apply' : 'Review & build'),
        h('p', { class: 'lede' }, isDarwin()
          ? 'Check what changes and when each change lands. kertweaker shows the commands; it only runs them if you ask and are root, and it never installs a kernel.'
          : 'Check what changes, choose how to build, then start. kbuild resolves dependencies first and you are told about anything that did not stick.')),
    ];

    if (S.previewError) {
      out.push(h('div', { class: 'notice error' }, h('span', { class: 'tag' }, 'Error'), S.previewError));
    }

    if (p) {
      const r = p.resolved;
      const notes = r.notes.map((n) =>
        h('div', { class: 'notice ' + (n.level === 'safe' ? '' : n.level) },
          h('span', { class: 'tag' }, n.level === 'risky' ? 'Risky' : n.level === 'error' ? 'Invalid' : 'Note'),
          h('span', {}, n.text)));
      const conflicts = r.conflicts.map((c) =>
        h('div', { class: 'notice caution' }, h('span', { class: 'tag' }, 'Override'),
          h('span', {}, c.winning_tweak === 'extra_options' ? 'Your extra options set ' : `${originName(c.winning_tweak)} needs `,
            h('code', {}, `${c.symbol}=${c.winning_value}`),
            `, replacing ${c.previous_value} from "${originName(c.previous_tweak)}".`)));
      if (notes.length || conflicts.length) out.push(h('div', { class: 'stack' }, notes, conflicts));

      // --------------------------------------------------- what, and when
      if (isDarwin() && p.scopes && p.scopes.length) {
        out.push(h('section', { class: 'card stack' },
          h('h2', {}, 'When these changes land'),
          h('div', { class: 'table-wrap' }, h('table', {},
            h('thead', {}, h('tr', {}, h('th', {}, 'Kind'), h('th', {}, 'Changes'), h('th', {}, 'Takes effect'), h('th', {}, 'Needs root'))),
            h('tbody', {}, p.scopes.map((sc) =>
              h('tr', {},
                h('td', {}, sc.label),
                h('td', {}, String(sc.count)),
                h('td', {}, sc.when),
                h('td', {}, sc.needs_root ? 'yes' : 'no'))))))));
      }
      if (isDarwin() && p.steps && p.steps.length) {
        out.push(h('section', { class: 'card stack' },
          h('h2', {}, 'The commands this would run'),
          h('p', { class: 'desc' },
            'Shown in full so you can read them before anything happens. Run them yourself, or tick "Apply for me" below to have kertweaker run them as root.'),
          ...p.steps.map((st) => h('div', { class: 'cmd-row' },
            h('code', {}, st.command),
            h('button', { class: 'btn small', onclick: () => copy(st.command) }, 'Copy'))),
          h('div', { class: 'actions' },
            h('button', {
              class: 'btn small',
              onclick: () => copy(p.steps.map((st) => st.command).join('\n')),
            }, 'Copy all')),
          p.sysctl_conf
            ? h('details', {},
                h('summary', {}, 'Keeping the sysctls after a reboot'),
                h('div', { class: 'stack' },
                  h('p', { class: 'desc' },
                    'A sysctl is gone at the next boot. macOS reapplies what is in /etc/sysctl.conf, which does not exist by default - create it with these lines:'),
                  h('pre', { class: 'fragment' }, p.sysctl_conf),
                  h('div', { class: 'actions' },
                    h('button', { class: 'btn small', onclick: () => copy(p.sysctl_conf) }, 'Copy lines'))))
            : null));
      }

      // ------------------------------------------------------------- diff
      const diffCard = h('section', { class: 'card stack' }, h('h2', {}, 'What will change'));
      if (p.base.available) {
        diffCard.append(h('p', { class: 'desc' },
          `${p.change_count} of the ${r.symbol_count} requested options differ from ${p.base.description} `,
          isDarwin()
            ? `(${p.base.enabled} sysctls readable, ${p.base.modules} XNU options in the tree).`
            : `(${p.base.enabled} options on, ${p.base.modules} as modules).`,
          p.already_set ? ` ${p.already_set} are already set the way you want.` : ''));
        if (p.changes.length) {
          diffCard.append(h('div', { class: 'table-wrap' }, h('table', {},
            h('thead', {}, h('tr', {}, h('th', {}, 'Because of'), h('th', {}, 'Before'), h('th', {}, 'After'))),
            h('tbody', {}, p.changes.map((c) =>
              h('tr', { class: c.kind },
                h('td', { class: 'why' }, originName(c.tweak)),
                h('td', { class: 'mono before' }, c.before || '(absent)'),
                h('td', { class: 'mono after' }, c.after)))))));
          diffCard.append(h('p', { class: 'desc' }, isDarwin()
            ? 'This is your request. Every sysctl is read back after it is set, so anything the kernel refused is reported rather than assumed.'
            : 'This is your request. kbuild then resolves dependencies, and the build reports anything it changed.'));
          if (p.change_count > p.changes.length) {
            diffCard.append(h('p', { class: 'desc' }, `Showing the first ${p.changes.length} of ${p.change_count}.`));
          }
        } else if (r.symbol_count) {
          diffCard.append(h('div', { class: 'notice good' }, h('span', { class: 'tag' }, 'No change'),
            'The starting config already has every option you asked for.'));
        } else {
          diffCard.append(h('p', { class: 'empty' }, 'No tweaks selected, so the build will use the starting config as it is.'));
        }
      } else {
        diffCard.append(h('div', { class: 'notice' }, h('span', { class: 'tag' }, 'No comparison'), h('span', {}, p.base.error)));
        // Nothing to diff against, but what is being asked for - and by what -
        // is still worth seeing before a build.
        const rows = Object.entries(r.fragment);
        if (rows.length) {
          diffCard.append(h('div', { class: 'table-wrap' }, h('table', {},
            h('thead', {}, h('tr', {}, h('th', {}, 'Because of'), h('th', {}, 'Requested'))),
            h('tbody', {}, rows.map(([sym, val]) =>
              h('tr', { class: val == null ? 'disabled' : 'enabled' },
                h('td', { class: 'why' }, originName(r.origin[sym])),
                h('td', { class: 'mono after' }, val == null ? `# ${sym} is not set` : `${sym}=${val}`)))))));
        }
      }
      if (r.localmodconfig) {
        diffCard.append(h('div', { class: 'notice caution' }, h('span', { class: 'tag' }, 'Trim'),
          s.loaded_module_count
            ? `Before your tweaks are applied, the config is trimmed to the ${s.loaded_module_count} modules loaded right now. Plug in anything you want supported first.`
            : 'No modules are loaded on this machine right now, so trimming switches off every driver that is built as a module. That is only right if this kernel already has everything it needs built in.'));
      }
      if (r.symbol_count) {
        diffCard.append(h('details', {},
          h('summary', {}, isDarwin()
            ? `Tunables (${r.symbol_count} keys)`
            : `Config fragment (${r.symbol_count} options)`),
          h('div', { class: 'stack' },
            h('pre', { class: 'fragment' }, r.fragment_text),
            h('div', { class: 'actions' },
              h('button', { class: 'btn small', onclick: () => copy(r.fragment_text) }, 'Copy fragment')))));
      }
      out.push(diffCard);
    } else if (!S.previewError) {
      out.push(h('p', { class: 'loading' }, 'Working out what changes...'));
    }

    // ------------------------------------------------------------- extras
    out.push(h('section', { class: 'card stack' },
      h('h2', {}, 'Extra options'),
      h('p', { class: 'desc' }, isDarwin()
        ? 'For anything the catalog does not cover, one per line. Each key says which mechanism it belongs to: sysctl:, bootarg: or xnu:. They win over the tweaks above, and each override is listed.'
        : 'For anything the catalog does not cover: raw config lines, one per line. They win over the tweaks above, and each override is listed.'),
      h('textarea', {
        placeholder: isDarwin()
          ? 'sysctl:kern.maxfiles=131072\nbootarg:keepsyms=1\nxnu:CONFIG_DTRACE=y\n# bootarg:-v is not set'
          : 'CONFIG_USB_SERIAL=m\n# CONFIG_BT is not set',
        'aria-label': 'Extra options',
        oninput: (e) => { S.extra = e.target.value; persist(); schedulePreview(600); },
      }, S.extra)));

    // ----------------------------------------------------------- software
    if (!isDarwin() && p && (S.software.length || packageList().length)) {
      out.push(softwareCard(p.software_plan, false));
    }

    // --------------------------------------------------------------- save
    const nameInput = h('input', {
      type: 'text', placeholder: 'e.g. my-desktop', value: S.name, 'aria-label': 'Name for this kernel',
      oninput: (e) => { S.name = e.target.value; persist(); },
    });
    const embed = h('input', { type: 'checkbox' });
    out.push(h('section', { class: 'card stack' },
      h('h2', {}, 'Save this kernel'),
      h('p', { class: 'desc' }, 'A .kernel file holds everything on this page - tweaks, extra options, software and build settings - so you can rebuild it later, on another machine, or share it.'),
      h('label', { class: 'field' }, h('span', {}, 'Name'), nameInput),
      h('label', { class: 'check' }, embed,
        h('span', {}, 'Include the full starting config',
          h('span', { class: 'sub' }, 'Makes the file rebuild this exact kernel anywhere, instead of starting from whatever kernel the other machine runs. Adds a few hundred kilobytes.'))),
      h('div', { class: 'actions' },
        h('button', { class: 'btn primary', onclick: () => saveKernelFile(S.name.trim(), embed.checked) }, 'Save .kernel file'),
        h('button', {
          class: 'btn',
          onclick: async () => {
            try {
              await api('saved', {
                name: S.name, selections: S.selections, extra: S.extra,
                software: S.software, packages: packageList(),
              });
              S.saved = await api('saved');
              toast('Kept on the Start page');
            } catch (e) { toast(e.message); }
          },
        }, 'Keep in kertweaker'))));

    // -------------------------------------------------------- build options
    const b = S.build;
    const forcedClang = !!(p && p.resolved.needs_clang);
    const setBuild = (patch) => { Object.assign(S.build, patch); persist(); };
    const output = (value, label, sub) =>
      h('label', { class: 'option' + (b.output === value ? ' selected' : '') },
        h('input', { type: 'radio', name: 'output', checked: b.output === value, onchange: () => { setBuild({ output: value }); render(); } }),
        h('span', { class: 'label' }, label), h('span', { class: 'sub' }, sub));
    const touchesRuntime = !!(p && p.scopes && p.scopes.some((sc) => sc.id === 'sysctl' || sc.id === 'bootarg'));
    out.push(h('section', { class: 'card stack' },
      h('h2', {}, isDarwin() ? 'How to apply' : 'Build options'),
      h('div', { class: 'row-2' },
        h('label', { class: 'field' },
          h('span', {}, `Parallel jobs (this machine has ${s.cpu.threads} threads; ${s.suggested_jobs} suggested for its RAM)`),
          h('input', {
            type: 'number', min: 1, max: 256, value: b.jobs,
            oninput: (e) => setBuild({ jobs: Math.max(1, Math.min(256, parseInt(e.target.value, 10) || 1)) }),
          }))),
      // XNU builds a kernel image and there is no package format to put it in,
      // and it always compiles with clang, so neither choice exists on Darwin.
      isDarwin()
        ? null
        : h('div', { class: 'options', role: 'radiogroup', 'aria-label': 'Output format' },
            output('image', 'Kernel image + modules', 'Built in the tree. You install it with make modules_install install.'),
            output('deb', 'Debian packages (.deb)' + (s.package_family === 'deb' ? ' - recommended here' : ''),
              'Installs and uninstalls cleanly with dpkg, and your bootloader updates itself.'),
            output('rpm', 'RPM packages' + (s.package_family === 'rpm' ? ' - recommended here' : ''),
              'For Fedora, RHEL and openSUSE.')),
      isDarwin()
        ? null
        : h('label', { class: 'check' },
            h('input', {
              type: 'checkbox', checked: b.llvm || forcedClang, disabled: forcedClang,
              onchange: (e) => setBuild({ llvm: e.target.checked }),
            }),
            h('span', {}, 'Build with clang (LLVM=1)', h('span', { class: 'sub' },
              forcedClang
                ? 'Switched on by your link-time optimisation tweak, which only clang supports.'
                : 'Use clang and lld instead of gcc. Both need to be installed.'))),
      isDarwin() && touchesRuntime
        ? h('label', { class: 'check' },
            h('input', {
              type: 'checkbox', checked: b.apply, disabled: !s.is_root,
              onchange: (e) => { setBuild({ apply: e.target.checked }); renderMain(); },
            }),
            h('span', {}, 'Apply for me', h('span', { class: 'sub' },
              s.is_root
                ? 'Run the sysctl and nvram commands above, then read every sysctl back to confirm it took. Without this, kertweaker only shows them.'
                : 'Needs root. kertweaker is running as your normal user, which is where it should run - copy the commands above and run them yourself.')))
        : null,
      h('label', { class: 'check' },
        h('input', { type: 'checkbox', checked: b.clean, onchange: (e) => setBuild({ clean: e.target.checked }) }),
        h('span', {}, 'Clean the tree first', h('span', { class: 'sub' }, 'Slower, but rules out stale objects after big config changes.')))));

    if (risk === 'risky') {
      out.push(h('label', { class: 'notice risky check' },
        h('input', { type: 'checkbox', checked: S.acceptRisk, onchange: (e) => { S.acceptRisk = e.target.checked; renderMain(); } }),
        h('span', {}, h('strong', {}, 'This selection includes risky options. '),
          'They can leave this machine unbootable or less secure. I have read the notes above and want to build anyway.')));
    }

    const lacking = isDarwin() ? [] : s.tools.filter((t) => t.output === b.output && !t.found);
    if (lacking.length) {
      const pkgs = [...new Set(lacking.map((t) => t.package).filter(Boolean))];
      const cmd = s.packages.install_prefix && pkgs.length ? `${s.packages.install_prefix} ${pkgs.join(' ')}` : null;
      out.push(h('div', { class: 'notice error stack' },
        h('span', {}, h('span', { class: 'tag' }, 'Blocked '),
          `Building ${b.output === 'deb' ? 'Debian' : 'RPM'} packages needs ${lacking.map((t) => t.tool).join(', ')}, which ${lacking.length === 1 ? 'is' : 'are'} not installed. Install ${lacking.length === 1 ? 'it' : 'them'} and restart kertweaker, or pick "Kernel image + modules".`),
        cmd ? h('div', { class: 'cmd-row' }, h('code', {}, cmd),
          h('button', { class: 'btn small', onclick: () => copy(cmd) }, 'Copy')) : null));
    }
    const busy = S.job && S.job.status === 'running';
    const cannot = (risk === 'risky' && !S.acceptRisk) || busy;
    const nothingSelected = !!(p && !p.resolved.symbol_count);
    if (isDarwin()) {
      const notHere = !S.system.on_host;
      if (notHere) {
        out.push(h('div', { class: 'notice error' }, h('span', { class: 'tag' }, 'Blocked'),
          h('span', {}, 'Nothing can be applied or built from here: this is not a Mac. Save this as a .kernel file and open it on one.')));
      }
      const needsXnu = !!(p && p.scopes && p.scopes.some((sc) => sc.id === 'xnu'));
      const haveSource = S.source.mode === 'local' ? !!S.source.path.trim() : !!S.source.version;
      if (needsXnu && !haveSource) {
        out.push(h('div', { class: 'notice error' }, h('span', { class: 'tag' }, 'Blocked'),
          h('span', {}, 'This selection includes XNU build options, so it needs a source tree. Choose or download one in Step 2.')));
      }
      out.push(h('div', { class: 'actions' },
        h('button', {
          class: 'btn primary',
          disabled: cannot || notHere || nothingSelected || (needsXnu && !haveSource),
          onclick: () => startBuild(false),
        }, needsXnu ? 'Build XNU' : S.build.apply ? 'Apply changes' : 'Work out the changes'),
        h('button', {
          class: 'btn', disabled: cannot || notHere || nothingSelected,
          onclick: () => startBuild(true),
        }, 'Check without changing anything'),
        busy ? h('span', { class: 'empty' }, 'Something is already running.') : null));
      return out;
    }
    const blocked = s.packages.missing_required.length > 0 || lacking.length > 0;
    if (s.packages.missing_required.length) {
      out.push(h('div', { class: 'notice error' }, h('span', { class: 'tag' }, 'Blocked'),
        h('span', {}, `Building needs: ${s.packages.missing_required.join(', ')}. You can still write the config. Install command: `,
          h('code', {}, s.packages.install_command || 'see your distribution'))));
    }
    out.push(h('div', { class: 'actions' },
      h('button', { class: 'btn primary', disabled: cannot || blocked, onclick: () => startBuild(false) }, 'Build kernel'),
      h('button', { class: 'btn', disabled: cannot, onclick: () => startBuild(true) }, 'Write config only'),
      busy ? h('span', { class: 'empty' }, 'A build is already running.') : null));
    return out;
  }

  // -------------------------------------------------------------------- build
  async function startBuild(configOnly) {
    try {
      const res = await api('build', {
        ...recipePayload(),
        jobs: S.build.jobs, output: S.build.output, llvm: S.build.llvm, clean: S.build.clean,
        config_only: configOnly, accept_risk: S.acceptRisk,
        // On Darwin, "install" means run the sysctl and nvram commands. It is
        // never a kernel install, and it still needs root.
        install: isDarwin() ? !!S.build.apply && !configOnly : false,
      });
      attach(res.id);
      go('build');
    } catch (e) {
      toast(e.message);
    }
  }

  let stream = null;
  let logLines = 0;
  let lastUpdate = 0;
  const B = {}; // persistent build-view nodes, so updates never reset the log scroll

  function attach(id) {
    if (stream) stream.close();
    S.jobId = id;
    S.job = null;
    logLines = 0;
    B.root = null;
    open(0);
  }

  function open(from) {
    stream = new EventSource(`/api/jobs/${encodeURIComponent(S.jobId)}/events?from=${from}`);
    stream.addEventListener('update', (e) => onUpdate(JSON.parse(e.data)));
    stream.addEventListener('end', () => stream.close());
    stream.onerror = () => {
      // EventSource would reconnect with the original cursor and replay the
      // log, so reconnect by hand from where we actually are.
      stream.close();
      if (S.job && S.job.status === 'running') setTimeout(() => open(S.job.log_total || 0), 1000);
    };
  }

  function onUpdate(job) {
    const wasRunning = !S.job || S.job.status === 'running';
    S.job = job;
    lastUpdate = Date.now();
    if (S.view === 'build' && !S.search) {
      if (!B.root) renderMain(); else updateBuild(job.log);
    } else {
      // Lines are only kept in the DOM, so remember to refetch on next visit.
      B.root = null;
    }
    if (wasRunning && job.status !== 'running') {
      renderNav();
      toast(job.status === 'done' ? 'Build finished' : job.status === 'failed' ? 'Build failed' : 'Build cancelled');
    } else if (!$('#nav .dot')) {
      renderNav();
    }
  }

  const stageIcon = { pending: '·', running: '›', done: '✓', failed: '✕', skipped: '–' };

  function viewBuild() {
    if (!S.job) return [h('p', { class: 'loading' }, 'Connecting to the build...')];
    B.title = h('h1', {});
    B.pill = h('span', { class: 'pill' });
    B.cancel = h('button', {
      class: 'btn danger',
      onclick: async () => {
        B.cancel.disabled = true;
        try { await api(`jobs/${S.jobId}/cancel`, {}); } catch (e) { toast(e.message); }
      },
    }, 'Cancel build');
    B.meter = h('div', { class: 'meter' }, h('i', {}));
    B.meterLeft = h('span', {});
    B.meterRight = h('span', {});
    B.stages = h('ul', { class: 'stages' });
    B.log = h('pre', { class: 'log', tabindex: 0, 'aria-label': 'Build log' });
    B.result = h('div', { class: 'stack' });
    B.root = true;
    logLines = 0;

    // The page may have been reloaded mid-build: fetch the log so far.
    api(`jobs/${S.jobId}?from=0`).then((full) => { if (B.root) { B.log.replaceChildren(); logLines = 0; updateBuild(full.log, full); } });

    const nodes = [
      h('div', { class: 'build-head' }, B.title, B.pill, B.cancel),
      h('section', { class: 'card' }, B.meter, h('div', { class: 'meter-row' }, B.meterLeft, B.meterRight)),
      B.result,
      h('section', { class: 'card' }, h('h2', {}, 'Stages'), B.stages),
      h('section', { class: 'card stack' }, h('h2', {}, 'Log'), B.log),
    ];
    updateBuild([]);
    return nodes;
  }

  function appendLog(lines) {
    if (!lines || !lines.length) return;
    const follow = B.log.scrollHeight - B.log.scrollTop - B.log.clientHeight < 40;
    const frag = document.createDocumentFragment();
    for (const line of lines) {
      const cls = /\berror\b|\*\*\*|^make.*Error /i.test(line) ? 'err'
        : /\bwarning\b/i.test(line) ? 'warn'
        : line.startsWith('$ ') ? 'cmd' : '';
      frag.append(cls ? h('span', { class: cls }, line + '\n') : document.createTextNode(line + '\n'));
    }
    B.log.append(frag);
    logLines += lines.length;
    while (B.log.childNodes.length > 4000) B.log.firstChild.remove();
    if (follow) B.log.scrollTop = B.log.scrollHeight;
  }

  function updateBuild(newLines, snapshot) {
    const job = snapshot || S.job;
    if (!job || !B.root) return;
    appendLog(newLines);

    const running = job.status === 'running';
    const tree = job.tree ? job.tree.split('/').pop() : 'kernel';
    B.title.textContent = running ? `Building ${tree}` : job.status === 'done' ? `Built ${tree}`
      : job.status === 'failed' ? 'Build failed' : 'Build cancelled';
    B.pill.className = 'pill ' + job.status;
    B.pill.textContent = job.status;
    B.cancel.hidden = !running;

    // Progress: a real percentage only when a previous build tells us how
    // many objects to expect. Otherwise say what we know and no more.
    const bar = B.meter.firstChild;
    const building = job.stages.some((st) => st.id === 'build' && st.state === 'running');
    if (!running) {
      B.meter.classList.remove('indeterminate');
      bar.style.width = job.status === 'done' ? '100%' : bar.style.width || '0%';
    } else if (building && job.objects_expected) {
      B.meter.classList.remove('indeterminate');
      bar.style.width = Math.min(99, (job.objects / job.objects_expected) * 100).toFixed(1) + '%';
    } else {
      B.meter.classList.add('indeterminate');
      bar.style.width = '';
    }
    const elapsed = job.elapsed + (running ? (Date.now() - lastUpdate) / 1000 : 0);
    B.meterLeft.textContent = building
      ? `${job.phase} - ${job.objects} objects` +
        (job.objects_expected ? ` of about ${job.objects_expected} (from your last build)` : '')
      : job.phase;
    B.meterRight.textContent = fmtDuration(elapsed);

    B.stages.replaceChildren(...job.stages.map((st) =>
      h('li', { class: st.state },
        h('span', { class: 'icon' }, stageIcon[st.state]),
        h('span', { class: 'title' }, st.title),
        h('span', { class: 'time' }, st.seconds != null && st.state !== 'pending' && st.state !== 'skipped' ? fmtDuration(st.seconds) : ''),
        st.detail ? h('span', { class: 'detail' }, st.detail) : null)));

    // ---------------------------------------------------------- results
    const res = [];
    if (job.status === 'failed') {
      res.push(h('div', { class: 'notice error' }, h('span', { class: 'tag' }, 'Failed'),
        h('span', {}, job.error, ' The first line in the log containing "error" is usually the real cause. Full log: ',
          h('code', {}, job.log_path))));
    }
    for (const line of job.advice || []) {
      res.push(h('div', { class: 'notice' }, h('span', { class: 'tag' }, 'Note'), h('span', {}, line)));
    }
    const darwinJob = job.platform === 'darwin';
    if (job.unapplied.length) {
      res.push(h('section', { class: 'card stack' },
        h('h2', {}, `${job.unapplied.length} option${job.unapplied.length === 1 ? '' : 's'} did not stick`),
        h('p', { class: 'desc' }, darwinJob
          ? 'These were read back after being set, and the value is not what was asked for - usually because the kernel clamps it, or because this release does not have that key at all.'
          : 'kbuild overrode these while resolving dependencies - usually because the option does not exist in this kernel version, or something it depends on is off.'),
        h('div', { class: 'table-wrap' }, h('table', {},
          h('thead', {}, h('tr', {}, h('th', {}, 'You asked for'), h('th', {}, 'You got'))),
          h('tbody', {}, job.unapplied.map((u) =>
            h('tr', {}, h('td', { class: 'mono' }, u.wanted), h('td', { class: 'mono after' }, u.actual))))))));
    }
    // Darwin only: written, but nothing can confirm it yet. Reporting these as
    // failures would be wrong, and reporting them as successes would be worse.
    if (darwinJob && job.deferred && job.deferred.length) {
      res.push(h('section', { class: 'card stack' },
        h('h2', {}, `${job.deferred.length} change${job.deferred.length === 1 ? '' : 's'} not in effect yet`),
        h('p', { class: 'desc' }, 'Nothing is wrong with these - they simply cannot be checked from here. A boot-arg is in NVRAM and the running kernel knows nothing about it; an XNU option only means something once you boot a kernel built from that tree.'),
        h('pre', { class: 'fragment' }, job.deferred.join('\n'))));
    }
    if (job.status === 'done') {
      if (job.artifacts.length) {
        res.push(h('section', { class: 'card stack' },
          h('h2', {}, 'What was built'),
          h('ul', { class: 'files' }, job.artifacts.map((a) =>
            h('li', {}, h('span', { class: 'path' }, a.path), h('span', { class: 'size' }, fmtBytes(a.bytes)))))));
      }
      if (job.next_steps.length) {
        res.push(h('section', { class: 'card stack' },
          h('h2', {}, job.artifacts.length ? (darwinJob ? 'What to do with it' : 'Install it') : 'Done'),
          job.artifacts.length
            ? h('p', { class: 'desc' }, darwinJob
                ? 'Read all of this before running any of it. Booting a kernel you built means turning off protections that exist for good reasons, and kertweaker will not do that for you.'
                : 'Run these yourself, in order. Keep your current kernel installed so you can pick it from the boot menu if the new one misbehaves.')
            : null,
          job.next_steps.map((cmd) => cmd.startsWith('sudo ')
            ? h('div', { class: 'cmd-row' }, h('code', {}, cmd),
                h('button', { class: 'btn small', onclick: () => copy(cmd) }, 'Copy'))
            : h('p', { class: 'desc' }, cmd))));
      }
    }
    if (job.status === 'done' && job.software && (job.software.commands.length || job.software.notes.length)) {
      res.push(softwareCard(job.software, true));
    }
    if (job.config_path) {
      res.push(h('div', { class: 'actions' },
        h('a', { class: 'btn', href: `/api/jobs/${encodeURIComponent(job.id)}/config` },
          darwinJob ? 'Download the tunables' : 'Download final .config'),
        !running ? h('button', { class: 'btn', onclick: () => go('review') }, 'Back to review') : null));
    }
    B.result.replaceChildren(...res);
  }

  // Keep the elapsed clock moving between server updates.
  setInterval(() => {
    if (S.view === 'build' && B.root && S.job && S.job.status === 'running') {
      B.meterRight.textContent = fmtDuration(S.job.elapsed + (Date.now() - lastUpdate) / 1000);
    }
  }, 1000);

  // ------------------------------------------------------------------- render
  function renderMain() {
    let nodes;
    if (S.search) nodes = viewSearch();
    else if (S.view === 'start') nodes = viewStart();
    else if (S.view === 'software') nodes = viewSoftware();
    else if (S.view === 'review') nodes = viewReview();
    else if (S.view === 'build') nodes = viewBuild();
    else nodes = viewGroup(S.catalog.groups.find((g) => g.id === S.view) || S.catalog.groups[0]);
    if (S.view !== 'build' || S.search) B.root = null;
    $('#main').replaceChildren(...nodes.flat(Infinity).filter(Boolean));
  }

  function render() {
    renderNav();
    renderMain();
    renderSummary();
  }

  /** Fill in whatever the current platform's state has not chosen yet. */
  function applyDefaults() {
    S.selections = sanitizeSelections(S.selections);
    S.software = isDarwin() ? [] : S.software.filter((id) => appById(id));
    if (!S.build.jobs) S.build.jobs = S.system.suggested_jobs;
    if (isDarwin()) {
      // XNU produces a kernel image; there is no package format to put it in.
      S.build.output = 'image';
      if (!S.machine && S.system.machine_config) S.machine = S.system.machine_config;
      // Darwin's "running" base is what sysctl reports, which exists whenever
      // we are actually on a Mac.
      if (!S.base.mode || (S.base.mode === 'running' && !S.system.on_host)) {
        S.base.mode = S.system.on_host ? 'running' : 'defconfig';
      }
      return;
    }
    if (!S.build.output) {
      const native = { deb: 'deb', rpm: 'rpm' }[S.system.package_family];
      const usable = native && !S.system.tools.some((t) => t.output === native && !t.found);
      S.build.output = usable ? native : 'image';
    }
    if (!S.base.mode || (S.base.mode === 'running' && !S.system.running_config)) {
      S.base.mode = S.system.running_config ? 'running' : 'defconfig';
    }
  }

  /** Versions and on-disk trees for the current platform. */
  function loadSources() {
    api(pq('releases')).then((r) => {
      S.releases = r;
      if (!r.releases.some((x) => x.version === S.source.version)) {
        S.source.version = r.latest_stable || (r.releases[0] || {}).version || '';
      }
      if (S.view === 'start') renderMain();
    }).catch(() => {});
    api(pq('trees')).then((t) => { S.trees = t; if (S.view === 'start') renderMain(); }).catch(() => {});
  }

  // --------------------------------------------------------------------- boot
  async function boot() {
    restore();
    try {
      [S.platforms, S.system, S.catalog] = await Promise.all([
        api('platforms'), api(pq('system')), api(pq('catalog')),
      ]);
    } catch (e) {
      $('#main').replaceChildren(h('div', { class: 'notice error' },
        h('span', { class: 'tag' }, 'Error'), `Could not load: ${e.message}`));
      return;
    }
    applyDefaults();
    renderChip();
    renderPlatformSwitch();
    render();

    $('#search').addEventListener('input', (e) => { S.search = e.target.value.trim(); renderNav(); renderMain(); });
    document.addEventListener('keydown', (e) => {
      if (e.key === '/' && !/^(INPUT|TEXTAREA|SELECT)$/.test(document.activeElement.tagName)) {
        e.preventDefault();
        $('#search').focus();
      }
    });

    // A .kernel file given on the command line is loaded straight in.
    api('preload').then(async (r) => {
      if (!r) return;
      await applyRecipe(r);
      S.view = 'start';
      render();
      toast(`Loaded "${r.name}"`);
    }).catch(() => {});

    loadSources();
    api('saved').then((p) => { S.saved = p; if (S.view === 'start') renderMain(); }).catch(() => {});
    // Reattach to a build that outlived a page reload.
    api('jobs').then((jobs) => {
      const last = jobs[jobs.length - 1];
      if (!last) return;
      attach(last.id);
      if (last.status === 'running') go('build');
    }).catch(() => {});
  }

  boot();
})();
