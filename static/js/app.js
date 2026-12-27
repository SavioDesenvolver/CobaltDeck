'use strict';

(() => {
  // ------------------------------------------------------------------------
  // Utilidades
  // ------------------------------------------------------------------------
  const $ = (sel, el = document) => el.querySelector(sel);
  const $$ = (sel, el = document) => [...el.querySelectorAll(sel)];
  const esc = (v) => String(v ?? '').replace(/[&<>"']/g, (c) => (
    { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]
  ));
  const nf1 = new Intl.NumberFormat('pt-BR', { maximumFractionDigits: 1 });
  const nf0 = new Intl.NumberFormat('pt-BR', { maximumFractionDigits: 0 });
  const clamp = (v, lo = 0, hi = 1) => Math.min(hi, Math.max(lo, v));

  const actionPaths = {
    close: 'M5 5l10 10M15 5L5 15',
    refresh: 'M16 7a6.5 6.5 0 1 0 .5 5M16 3v4h-4',
    download: 'M10 4v10M5 9l5 5 5-5M4 17h12',
    view: 'M2 10s3-5 8-5 8 5 8 5-3 5-8 5-8-5-8-5zM12 10a2 2 0 1 1-4 0 2 2 0 1 1 4 0z',
    moveCopy: 'M3 6h14m-4-4 4 4-4 4M17 14H3m4-4-4 4 4 4',
    rename: 'M4 12l9-9 4 4-9 9-5 1 1-5zM11 5l4 4',
    delete: 'M3 5h14M7 5V3h6v2M5 5l1 12h8l1-12M8 8v6m4-6v6',
    link: 'M8 12l4-4M7 9l-2 2a2.8 2.8 0 0 0 4 4l2-2m-2-6 2-2a2.8 2.8 0 0 1 4 4l-2 2',
  };
  const actionIcon = (name) => `<svg class="action-icon" viewBox="0 0 20 20" aria-hidden="true" focusable="false"><path d="${actionPaths[name]}" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/></svg>`;

  function fmtBytes(n) {
    if (n == null) return '—';
    const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB', 'PiB'];
    let i = 0;
    let v = Math.abs(n);
    while (v >= 1024 && i < units.length - 1) { v /= 1024; i += 1; }
    return `${i === 0 ? nf0.format(v) : nf1.format(v)} ${units[i]}`;
  }
  const fmtRate = (n) => `${fmtBytes(n)}/s`;
  function fmtUptime(sec) {
    const d = Math.floor(sec / 86400);
    const h = Math.floor((sec % 86400) / 3600);
    const m = Math.floor((sec % 3600) / 60);
    if (d) return `${d} d ${h} h`;
    if (h) return `${h} h ${m} min`;
    return m ? `${m} min` : `${Math.floor(sec)} s`;
  }
  const plural = (n, one, many) => `${nf0.format(n)} ${n === 1 ? one : many}`;
  const setText = (el, text) => { if (el && el.textContent !== text) el.textContent = text; };

  let toastTimer;
  function toast(message, isError = false) {
    const el = $('#toast');
    el.textContent = message;
    el.classList.toggle('error', isError);
    el.classList.add('show');
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => el.classList.remove('show'), isError ? 5000 : 2600);
  }

  let sessionGeneration = 0;
  async function api(path, options = {}) {
    const generation = sessionGeneration;
    const res = await fetch(path, {
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json' },
      ...options,
    });
    if (res.status === 401 && !path.endsWith('/login')) {
      if (generation === sessionGeneration) showLogin();
      throw new Error('Sessão expirada. Entre de novo.');
    }
    if (!res.ok) {
      const body = await res.json().catch(() => null);
      const message = typeof body?.detail === 'string' ? body.detail : `Erro ${res.status}`;
      throw Object.assign(new Error(message), { status: res.status, body });
    }
    const body = await res.json();
    // As operações de arquivos retornam falhas de I/O no JSON, com HTTP 200.
    if (path.startsWith('/api/files/') && typeof body.error === 'string') throw new Error(body.error);
    return body;
  }

  // ------------------------------------------------------------------------
  // Estado compartilhado
  // ------------------------------------------------------------------------
  const store = { active: false, user: '', home: '/', sys: null, hist: [], last: null, accent: null, betaMedia: false, infraEnabled: false };
  const hooks = { sample: [], hello: [] };
  let viewCleanup = [];

  function setBetaMedia(enabled) {
    store.betaMedia = Boolean(enabled);
    const navItem = $('#nav-media-item');
    if (navItem) navItem.hidden = !store.betaMedia;
  }

  // O item só aparece quando o backend Rust informa Data Center Mode ativo.
  function setInfrastructure(enabled) {
    store.infraEnabled = Boolean(enabled);
    const navItem = $('#nav-infra-item');
    if (navItem) navItem.hidden = !store.infraEnabled;
  }

  // ------------------------------------------------------------------------
  // Tema
  // ------------------------------------------------------------------------
  const THEMES = [
    { id: 'navy', label: 'Azul escuro' },
    { id: 'light', label: 'Claro' },
    { id: 'black', label: 'Preto' },
  ];
  const currentTheme = () => document.documentElement.dataset.theme || 'navy';
  function setTheme(id) {
    document.documentElement.dataset.theme = id;
    try { localStorage.setItem('painel-theme', id); } catch { /* sem armazenamento */ }
    $$('[data-theme-btn]').forEach((b) => b.setAttribute('aria-pressed', String(b.dataset.themeBtn === id)));
    $$('.theme-pick').forEach((b) => b.setAttribute('aria-pressed', String(b.dataset.t === id)));
    applyAccent(store.accent);
  }

  // Cor principal: guardada por usuário no servidor e aplicada sobre qualquer tema.
  const ACCENTS = [
    { hex: '#4aa8ff', label: 'Azul' },
    { hex: '#36d6c0', label: 'Turquesa' },
    { hex: '#38d49a', label: 'Verde' },
    { hex: '#a595ff', label: 'Violeta' },
    { hex: '#ff6fae', label: 'Rosa' },
    { hex: '#ffb64a', label: 'Laranja' },
    { hex: '#ff6b7a', label: 'Vermelho' },
  ];
  const ACCENT_VARS = ['--accent', '--accent-ink', '--c-cpu', '--c-down'];
  const rgbOf = (hex) => { const n = parseInt(hex.slice(1), 16); return [n >> 16, (n >> 8) & 255, n & 255]; };
  const toHex = (rgb) => `#${rgb.map((v) => Math.round(v).toString(16).padStart(2, '0')).join('')}`;
  function applyAccent(hex) {
    store.accent = hex;
    const root = document.documentElement;
    if (!hex) {
      ACCENT_VARS.forEach((v) => root.style.removeProperty(v));
    } else {
      // No tema claro as cores vivas perdem contraste; escurece um pouco.
      const rgb = rgbOf(hex).map((v) => (currentTheme() === 'light' ? v * 0.72 : v));
      const color = toHex(rgb);
      const lum = (0.2126 * rgb[0] + 0.7152 * rgb[1] + 0.0722 * rgb[2]) / 255;
      root.style.setProperty('--accent', color);
      root.style.setProperty('--c-cpu', color);
      root.style.setProperty('--c-down', color);
      root.style.setProperty('--accent-ink', lum > 0.55 ? '#04122b' : '#ffffff');
    }
    colorCache.clear();
    charts.forEach((c) => c.draw());
    // Atualiza o ponto de cor na topbar e eventuais botões na tela de Configurações
    const dot = $('#accent-quick-btn');
    if (dot) dot.style.background = hex || getComputedStyle(document.documentElement).getPropertyValue('--accent').trim() || '#4aa8ff';
    $$('.accent-btn').forEach((b) => b.setAttribute('aria-pressed', String(b.dataset.accent === hex)));
    const sAcc = $('#s-accent');
    if (sAcc && document.activeElement !== sAcc) sAcc.value = hex || '#4aa8ff';
  }

  // ---- Seletor rápido de cor na topbar ------------------------------------
  function initAccentQuick() {
    const btn = $('#accent-quick-btn');
    const menu = $('#accent-quick-menu');
    const swatches = $('#accent-quick-swatches');
    const colorInput = $('#accent-quick-color');
    const resetBtn = $('#accent-quick-reset');
    if (!btn) return;

    // Preenche os swatches
    swatches.innerHTML = ACCENTS.map((a) =>
      `<button type="button" class="aq-swatch" data-hex="${a.hex}" style="background:${a.hex}" title="${a.label}" aria-label="${a.label}"></button>`
    ).join('');

    function openMenu() {
      menu.hidden = false;
      btn.setAttribute('aria-expanded', 'true');
      colorInput.value = store.accent || '#4aa8ff';
      markSwatches();
    }
    function closeMenu() {
      menu.hidden = true;
      btn.setAttribute('aria-expanded', 'false');
    }

    btn.addEventListener('click', (e) => {
      e.stopPropagation();
      menu.hidden ? openMenu() : closeMenu();
    });
    document.addEventListener('click', (e) => {
      if (!e.target.closest('#accent-quick')) closeMenu();
    });
    document.addEventListener('keydown', (e) => {
      if (e.key === 'Escape') closeMenu();
    });

    function markSwatches() {
      $$('.aq-swatch', swatches).forEach((s) =>
        s.setAttribute('aria-pressed', String(s.dataset.hex === store.accent))
      );
    }

    async function saveAccent(hex) {
      const before = store.accent;
      applyAccent(hex);
      markSwatches();
      try {
        await api('/api/preferences', { method: 'POST', body: JSON.stringify({ accent: hex }) });
        toast(hex ? 'Cor salva no seu usuário' : 'Cor padrão restaurada');
      } catch {
        applyAccent(before);
        markSwatches();
        toast('Erro ao salvar a cor.', true);
      }
    }

    swatches.addEventListener('click', (e) => {
      const s = e.target.closest('.aq-swatch');
      if (s) { saveAccent(s.dataset.hex); closeMenu(); }
    });
    colorInput.addEventListener('input', (e) => { applyAccent(e.target.value); markSwatches(); });
    colorInput.addEventListener('change', (e) => { saveAccent(e.target.value); });
    resetBtn.addEventListener('click', () => {
      saveAccent(null);
      closeMenu();
    });
  }

  // ------------------------------------------------------------------------
  // Gráficos em tempo real (canvas, sem bibliotecas)
  // ------------------------------------------------------------------------
  const colorCache = new Map();
  const cssVar = (name) => {
    if (!colorCache.has(name)) colorCache.set(name, getComputedStyle(document.documentElement).getPropertyValue(name).trim());
    return colorCache.get(name);
  };
  function withAlpha(color, alpha) {
    const m = /^#([0-9a-f]{6})$/i.exec(color);
    if (!m) return color;
    const n = parseInt(m[1], 16);
    return `rgba(${n >> 16}, ${(n >> 8) & 255}, ${n & 255}, ${alpha})`;
  }
  function niceMax(v) {
    if (v <= 0) return 1;
    const exp = 10 ** Math.floor(Math.log10(v));
    const f = v / exp;
    return (f <= 1 ? 1 : f <= 2 ? 2 : f <= 5 ? 5 : 10) * exp;
  }

  const charts = new Set();

  class LiveChart {
    constructor(canvas, opts) {
      this.canvas = canvas;
      this.ctx = canvas.getContext('2d');
      this.o = { window: 90, max: null, fmt: String, autoFeed: true, ...opts };
      this.rows = [];
      this.hover = null;
      this.w = 0;
      this.h = 0;
      this.ro = new ResizeObserver(() => this.resize());
      this.ro.observe(canvas.parentElement);
      canvas.addEventListener('mousemove', (e) => {
        this.hover = e.clientX - canvas.getBoundingClientRect().left;
        this.draw();
      });
      canvas.addEventListener('mouseleave', () => { this.hover = null; this.draw(); });
      charts.add(this);
      this.resize();
    }

    destroy() { this.ro.disconnect(); charts.delete(this); }

    feed(rows = store.hist) { this.rows = rows.map(this.o.rowFn); this.draw(); }

    resize() {
      const rect = this.canvas.parentElement.getBoundingClientRect();
      const dpr = window.devicePixelRatio || 1;
      this.w = rect.width;
      this.h = rect.height;
      this.canvas.width = Math.max(1, Math.round(rect.width * dpr));
      this.canvas.height = Math.max(1, Math.round(rect.height * dpr));
      this.ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      this.draw();
    }

    draw() {
      const { ctx, o } = this;
      const W = this.w;
      const H = this.h;
      if (!W || !H) return;
      ctx.clearRect(0, 0, W, H);
      const n = Math.min(this.rows.length, o.window);
      const rows = this.rows.slice(-n);

      let max = o.max;
      if (max == null) {
        let m = 0;
        for (const r of rows) for (const v of r) m = Math.max(m, v || 0);
        max = niceMax(m * 1.12);
      }
      const padT = 8;
      const padB = 6;
      const plotH = H - padT - padB;
      const step = W / (o.window - 1);

      // Retícula, como numa tela de osciloscópio.
      ctx.lineWidth = 1;
      ctx.strokeStyle = cssVar('--grid');
      ctx.setLineDash([]);
      for (let i = 0; i <= 4; i += 1) {
        const y = Math.round(padT + (plotH * i) / 4) + 0.5;
        ctx.beginPath(); ctx.moveTo(0, y); ctx.lineTo(W, y); ctx.stroke();
      }
      for (let i = 1; i < 12; i += 1) {
        const x = Math.round((W * i) / 12) + 0.5;
        ctx.beginPath(); ctx.moveTo(x, padT); ctx.lineTo(x, H - padB); ctx.stroke();
      }

      const xAt = (i) => W - (n - 1 - i) * step;
      const yAt = (v) => padT + plotH * (1 - clamp((v || 0) / max));

      o.series.forEach((s, si) => {
        if (!n) return;
        const color = cssVar(s.color);
        ctx.beginPath();
        rows.forEach((r, i) => (i ? ctx.lineTo(xAt(i), yAt(r[si])) : ctx.moveTo(xAt(i), yAt(r[si]))));
        ctx.save();
        ctx.lineWidth = 2;
        ctx.lineJoin = 'round';
        ctx.strokeStyle = color;
        ctx.stroke();
        ctx.restore();
        ctx.lineTo(xAt(n - 1), H - padB);
        ctx.lineTo(xAt(0), H - padB);
        ctx.closePath();
        const g = ctx.createLinearGradient(0, padT, 0, H);
        g.addColorStop(0, withAlpha(color, o.series.length > 1 ? 0.16 : 0.3));
        g.addColorStop(1, withAlpha(color, 0));
        ctx.fillStyle = g;
        ctx.fill();
      });

      ctx.fillStyle = cssVar('--muted');
      ctx.font = `11.5px ${getComputedStyle(document.body).fontFamily}`;
      ctx.textBaseline = 'top';
      ctx.fillText(o.fmt(max), 8, padT + 3);

      if (this.hover != null && n) {
        const idx = clamp(Math.round((this.hover - xAt(0)) / step), 0, n - 1);
        const x = xAt(idx);
        ctx.strokeStyle = cssVar('--muted');
        ctx.setLineDash([3, 3]);
        ctx.beginPath(); ctx.moveTo(x, padT); ctx.lineTo(x, H - padB); ctx.stroke();
        ctx.setLineDash([]);
        const lines = [`há ${n - 1 - idx} s`, ...rows[idx].map((v) => o.fmt(v))];
        const bw = 92;
        const bh = 8 + lines.length * 16;
        const bx = x + 10 + bw > W ? x - 10 - bw : x + 10;
        ctx.fillStyle = cssVar('--surface-2');
        ctx.strokeStyle = cssVar('--line');
        ctx.beginPath(); ctx.roundRect(bx, padT + 18, bw, bh, 8); ctx.fill(); ctx.stroke();
        ctx.fillStyle = cssVar('--text');
        lines.forEach((t, i) => ctx.fillText(t, bx + 8, padT + 24 + i * 16));
      }
    }
  }

  const refreshCharts = () => charts.forEach((c) => { if (c.o.autoFeed) c.feed(); });

  // ------------------------------------------------------------------------
  // Modal
  // ------------------------------------------------------------------------
  let modalCleanup = null;
  let modalOpener = null;

  function openModal({ title, subtitle, html, wide = false, onOpen }) {
    closeModal();
    modalOpener = document.activeElement;
    const root = $('#modal');
    root.innerHTML = `
      <div class="modal-card${wide ? ' wide' : ''}" role="dialog" aria-modal="true" aria-labelledby="modal-title">
        <header>
          <div><h2 id="modal-title">${esc(title)}</h2>${subtitle ? `<p>${esc(subtitle)}</p>` : ''}</div>
          <button type="button" class="icon-btn" data-close aria-label="Fechar">${actionIcon('close')}</button>
        </header>
        <div class="modal-body">${html}</div>
      </div>`;
    root.hidden = false;
    $('#app').inert = true;
    document.body.style.overflow = 'hidden';
    $('[data-close]', root).focus();
    const body = $('.modal-body', root);
    modalCleanup = onOpen ? onOpen(body) : null;
    return body;
  }

  function closeModal() {
    const root = $('#modal');
    if (root.hidden) return;
    if (modalCleanup) modalCleanup();
    modalCleanup = null;
    root.hidden = true;
    $('#app').inert = false;
    root.innerHTML = '';
    document.body.style.overflow = '';
    if (modalOpener && document.contains(modalOpener)) modalOpener.focus();
    modalOpener = null;
  }

  $('#modal').addEventListener('click', (e) => {
    if (e.target === e.currentTarget || e.target.closest('[data-close]')) closeModal();
  });
  document.addEventListener('keydown', (e) => {
    const root = $('#modal');
    if (root.hidden) return;
    if (e.key === 'Escape') { closeModal(); return; }
    if (e.key === 'Tab') {
      const items = $$('button, input, select, textarea, summary, [tabindex], a[href]', root)
        .filter((x) => x.tabIndex >= 0 && !x.matches(':disabled') && x.getClientRects().length);
      if (!items.length) return;
      const first = items[0];
      const last = items[items.length - 1];
      if (e.shiftKey && document.activeElement === first) { e.preventDefault(); last.focus(); }
      else if (!e.shiftKey && document.activeElement === last) { e.preventDefault(); first.focus(); }
    }
  });

  // Ativa elementos com role="button" pelo teclado.
  function onActivate(root, selector, handler) {
    root.addEventListener('click', (e) => {
      const el = e.target.closest(selector);
      if (el && root.contains(el)) handler(el, e);
    });
    root.addEventListener('keydown', (e) => {
      if (e.key !== 'Enter' && e.key !== ' ') return;
      const el = e.target.closest(selector);
      if (el && el === e.target) { e.preventDefault(); handler(el, e); }
    });
  }

  // ------------------------------------------------------------------------
  // Visão geral
  // ------------------------------------------------------------------------
  const fmtPct = (v) => `${nf1.format(v)}%`;
  const fmtWatts = (v) => `${nf1.format(v)} W`;

  function tileHtml({ id, cls, title, hint, body, label }) {
    return `
      <article class="tile ${cls}" ${id ? `data-open="${id}" tabindex="0" role="button" aria-label="${esc(label)}"` : ''}>
        <header><h2>${esc(title)}</h2><span class="hint" ${hint ? `id="${hint}"` : ''}></span></header>
        ${body}
      </article>`;
  }

  function viewOverview(root) {
    const sys = store.sys;
    root.innerHTML = `
      <section class="strip" aria-label="Informações do sistema">
        <div><span class="k">Sistema operacional</span><strong id="i-os"></strong></div>
        <div><span class="k">Kernel</span><strong id="i-kernel"></strong></div>
        <div><span class="k">Ligado há</span><strong id="i-up"></strong></div>
        <div><span class="k">Carga média</span><strong id="i-load">—</strong></div>
        <div><span class="k">Processador</span><strong id="i-cpu"></strong></div>
      </section>
      <div class="bento bento-overview">
        ${tileHtml({
          id: 'cpu', cls: 'tile-cpu', title: 'Processador', hint: 'cpu-hint', label: 'Processador, ver processos',
          body: `<div class="readout"><span class="num" id="cpu-val">0</span><span class="unit">%</span></div>
                 <div class="scope"><canvas></canvas></div>
                 <div class="cores" id="cores" aria-hidden="true"></div>`,
        })}
        ${tileHtml({
          id: 'power', cls: 'tile-pow', title: 'Consumo', hint: 'pow-hint', label: 'Consumo em watts, ver detalhes',
          body: `<div class="readout"><span class="num" id="pow-val">0</span><span class="unit">W</span></div>
                 <div class="sub" id="pow-src"></div>
                 <div class="scope"><canvas></canvas></div>`,
        })}
        ${tileHtml({
          id: 'ram', cls: 'tile-ram', title: 'Memória RAM', label: 'Memória RAM, ver processos',
          body: `<div class="readout"><span class="num" id="ram-val">0</span><span class="unit">%</span></div>
                 <div class="sub" id="ram-sub"></div>
                 <div class="scope"><canvas></canvas></div>`,
        })}
        ${tileHtml({
          id: 'net', cls: 'tile-net', title: 'Rede', hint: 'net-hint', label: 'Rede, ver processos e destinos',
          body: `<div class="net-reads">
                   <div class="net-read"><span class="label"><i style="background:var(--c-up)"></i>Upload</span>
                     <div class="readout"><span class="num" id="net-up">0</span><span class="unit" id="net-up-u">B/s</span></div></div>
                   <div class="net-read"><span class="label"><i style="background:var(--c-down)"></i>Download</span>
                     <div class="readout"><span class="num" id="net-down">0</span><span class="unit" id="net-down-u">B/s</span></div></div>
                 </div>
                 <div class="scope"><canvas></canvas></div>`,
        })}
      </div>`;

    const canvases = $$('canvas', root);
    const mk = (i, opts) => new LiveChart(canvases[i], opts);
    const made = [
      mk(0, { series: [{ color: '--c-cpu' }], max: 100, fmt: fmtPct, rowFn: (h) => [h.cpu] }),
      mk(1, { series: [{ color: '--c-pow' }], fmt: fmtWatts, rowFn: (h) => [h.w || 0] }),
      mk(2, { series: [{ color: '--c-ram' }], max: 100, fmt: fmtPct, rowFn: (h) => [h.ram] }),
      mk(3, { series: [{ color: '--c-up' }, { color: '--c-down' }], fmt: fmtRate, rowFn: (h) => [h.up, h.down] }),
    ];
    made.forEach((c) => c.feed());
    viewCleanup.push(() => made.forEach((c) => c.destroy()));

    const coresEl = $('#cores', root);
    let coreBars = [];
    const fillStatic = () => {
      const s = store.sys;
      if (!s) return;
      const debian = s.debian_version && /debian/i.test(s.os_name) ? ` (${s.debian_version})` : '';
      setText($('#i-os', root), `${s.os_pretty}${debian}`);
      setText($('#i-kernel', root), `${s.kernel} ${s.arch}`);
      setText($('#i-cpu', root), `${s.cpu_model} (${plural(s.cpu_threads, 'thread', 'threads')})`);
    };
    fillStatic();
    hooks.hello.push(fillStatic);

    const update = (m) => {
      setText($('#cpu-val', root), nf1.format(m.cpu));
      setText($('#cpu-hint', root), m.temp != null ? `${nf0.format(m.temp)} °C` : '');
      if (coreBars.length !== m.cores.length) {
        coresEl.innerHTML = m.cores.map(() => '<span><i></i></span>').join('');
        coreBars = $$('i', coresEl);
      }
      m.cores.forEach((v, i) => { coreBars[i].style.height = `${Math.max(v, 2)}%`; });
      setText($('#pow-val', root), nf1.format(m.power.w));
      setText($('#pow-src', root), m.power.label);
      setText($('#pow-hint', root), m.power.estimated ? 'estimado' : 'medido');
      setText($('#ram-val', root), nf1.format(m.ram.pct));
      const swap = m.swap.total ? `Swap: ${fmtBytes(m.swap.used)} de ${fmtBytes(m.swap.total)}` : 'Sem swap';
      $('#ram-sub', root).innerHTML = `<b>${fmtBytes(m.ram.used)}</b> de ${fmtBytes(m.ram.total)} em uso<br>${esc(swap)}`;
      const [upV, upU] = fmtRate(m.net.up).split(' ');
      const [dnV, dnU] = fmtRate(m.net.down).split(' ');
      setText($('#net-up', root), upV); setText($('#net-up-u', root), upU);
      setText($('#net-down', root), dnV); setText($('#net-down-u', root), dnU);
      setText($('#net-hint', root), m.net.nics.join(', '));
      setText($('#i-load', root), m.load.map((x) => nf1.format(x)).join(' / '));
      if (store.sys) setText($('#i-up', root), fmtUptime(m.ts - store.sys.boot_time));
    };
    if (store.last) update(store.last);
    hooks.sample.push(update);

    onActivate(root, '[data-open]', (el) => openDetail(el.dataset.open));
  }

  // ------------------------------------------------------------------------
  // Janelas de detalhe (CPU, RAM, consumo, rede)
  // ------------------------------------------------------------------------
  function openDetail(kind) {
    if (kind === 'cpu' || kind === 'ram') openProcessModal(kind);
    else if (kind === 'net') openNetworkModal();
    else if (kind === 'power') openPowerModal();
  }

  function makeTable(cols, defaultSort) {
    const wrap = document.createElement('div');
    wrap.className = 'table-wrap';
    wrap.innerHTML = '<table class="tbl"><thead><tr></tr></thead><tbody></tbody></table>';
    const state = { sort: defaultSort, dir: -1, filter: '', rows: [] };
    const headRow = $('thead tr', wrap);
    const body = $('tbody', wrap);
    cols.forEach((c) => {
      const th = document.createElement('th');
      th.textContent = c.t;
      th.dataset.k = c.k;
      th.tabIndex = 0;
      if (c.num) th.className = 'r';
      headRow.append(th);
    });
    const render = () => {
      const f = state.filter.toLowerCase();
      const col = cols.find((c) => c.k === state.sort);
      const val = (r) => (col.val ? col.val(r) : r[col.k]);
      const rows = state.rows
        .filter((r) => !f || `${r.name} ${r.cmd} ${r.user} ${r.pid}`.toLowerCase().includes(f))
        .sort((a, b) => {
          const x = val(a); const y = val(b);
          const cmp = typeof x === 'string' ? x.localeCompare(y, 'pt-BR') : (x > y) - (x < y);
          return cmp * state.dir;
        });
      body.innerHTML = rows.map((r) => `<tr>${cols.map((c) => `<td class="${c.num ? 'r' : ''}${c.cls ? ` ${c.cls}` : ''}">${c.cell(r)}</td>`).join('')}</tr>`).join('')
        || `<tr><td colspan="${cols.length}" class="muted">Nenhum processo encontrado.</td></tr>`;
      $$('th', headRow).forEach((th) => {
        if (th.dataset.k === state.sort) th.setAttribute('aria-sort', state.dir < 0 ? 'descending' : 'ascending');
        else th.removeAttribute('aria-sort');
      });
    };
    const sortBy = (th) => {
      const k = th.dataset.k;
      if (state.sort === k) state.dir *= -1; else { state.sort = k; state.dir = -1; }
      render();
    };
    headRow.addEventListener('click', (e) => { const th = e.target.closest('th'); if (th) sortBy(th); });
    headRow.addEventListener('keydown', (e) => {
      if (e.key === 'Enter' || e.key === ' ') { const th = e.target.closest('th'); if (th) { e.preventDefault(); sortBy(th); } }
    });
    return {
      el: wrap,
      update(rows) { state.rows = rows; render(); },
      filter(text) { state.filter = text; render(); },
    };
  }

  const nameCell = (r) => `<span title="${esc(r.cmd)}">${esc(r.name)}</span><span class="cmd">${esc(r.cmd)}</span>`;

  function poll(fn, ms) {
    let busy = false;
    let stopped = false;
    const tick = async () => {
      if (busy || stopped) return;
      busy = true;
      try { await fn(); } catch { /* o aviso de sessão ou erro já é tratado em api() */ }
      busy = false;
    };
    tick();
    const id = setInterval(tick, ms);
    return () => { stopped = true; clearInterval(id); };
  }

  function openProcessModal(kind) {
    const isCpu = kind === 'cpu';
    const cols = [
      { k: 'name', t: 'Processo', cls: 'name', cell: nameCell },
      { k: 'pid', t: 'PID', num: true, cell: (r) => r.pid },
      { k: 'user', t: 'Usuário', cell: (r) => esc(r.user) },
      isCpu
        ? { k: 'cpu', t: 'CPU', num: true, cell: (r) => fmtPct(r.cpu) }
        : { k: 'rss', t: 'Memória', num: true, cell: (r) => fmtBytes(r.rss) },
      isCpu
        ? { k: 'mem_pct', t: 'Memória', num: true, cell: (r) => fmtPct(r.mem_pct) }
        : { k: 'mem_pct', t: '% da RAM', num: true, cell: (r) => fmtPct(r.mem_pct) },
      { k: 'threads', t: 'Threads', num: true, cell: (r) => r.threads },
    ];
    openModal({
      title: isCpu ? 'Processos por uso de CPU' : 'Processos por uso de memória',
      subtitle: isCpu ? 'Percentual do processador inteiro, atualizado a cada 2 segundos.' : 'Memória residente de cada processo, atualizada a cada 2 segundos.',
      wide: true,
      html: `
        <div class="detail-top">
          <div class="scope"><canvas></canvas></div>
          <div class="stats" id="d-stats"></div>
        </div>
        <div class="toolbar"><input type="search" placeholder="Filtrar por nome, usuário ou PID" aria-label="Filtrar processos"><span class="muted" id="d-count"></span></div>
        <div id="d-table"></div>`,
      onOpen(body) {
        const chart = new LiveChart($('canvas', body), isCpu
          ? { series: [{ color: '--c-cpu' }], max: 100, window: 300, fmt: fmtPct, rowFn: (h) => [h.cpu] }
          : { series: [{ color: '--c-ram' }], max: 100, window: 300, fmt: fmtPct, rowFn: (h) => [h.ram] });
        chart.feed();
        const table = makeTable(cols, isCpu ? 'cpu' : 'rss');
        $('#d-table', body).append(table.el);
        $('input', body).addEventListener('input', (e) => table.filter(e.target.value));

        const stats = (m) => {
          $('#d-stats', body).innerHTML = isCpu
            ? `<div><span class="k">Uso agora</span><strong>${fmtPct(m.cpu)}</strong></div>
               <div><span class="k">Carga média (1, 5, 15 min)</span><strong>${m.load.map((x) => nf1.format(x)).join(' / ')}</strong></div>
               <div><span class="k">Temperatura</span><strong>${m.temp != null ? `${nf0.format(m.temp)} °C` : 'sem sensor'}</strong></div>`
            : `<div><span class="k">Em uso</span><strong>${fmtBytes(m.ram.used)}</strong></div>
               <div><span class="k">Total</span><strong>${fmtBytes(m.ram.total)}</strong></div>
               <div><span class="k">Swap</span><strong>${m.swap.total ? `${fmtBytes(m.swap.used)} de ${fmtBytes(m.swap.total)}` : 'desativada'}</strong></div>`;
        };
        if (store.last) stats(store.last);
        hooks.sample.push(stats);

        const stop = poll(async () => {
          const data = await api(`/api/processes?sort=${kind}&limit=100`);
          table.update(data.rows);
          setText($('#d-count', body), `${plural(data.rows.length, 'processo', 'processos')} listados`);
        }, 2000);
        return () => {
          stop();
          chart.destroy();
          hooks.sample = hooks.sample.filter((f) => f !== stats);
        };
      },
    });
  }

  function openPowerModal() {
    openModal({
      title: 'Consumo em watts',
      subtitle: 'Histórico dos últimos 5 minutos.',
      html: `
        <div class="detail-top">
          <div class="scope"><canvas></canvas></div>
          <div class="stats" id="d-stats"></div>
        </div>
        <div class="note" id="d-note"></div>`,
      onOpen(body) {
        const chart = new LiveChart($('canvas', body), { series: [{ color: '--c-pow' }], window: 300, fmt: fmtWatts, rowFn: (h) => [h.w || 0] });
        chart.feed();
        const stats = (m) => {
          const vals = store.hist.map((h) => h.w || 0);
          const avg = vals.reduce((a, b) => a + b, 0) / (vals.length || 1);
          $('#d-stats', body).innerHTML = `
            <div><span class="k">Agora</span><strong>${fmtWatts(m.power.w)}</strong></div>
            <div><span class="k">Média no período</span><strong>${fmtWatts(avg)}</strong></div>
            <div><span class="k">Pico no período</span><strong>${fmtWatts(Math.max(0, ...vals))}</strong></div>`;
          const note = $('#d-note', body);
          note.classList.toggle('warn', m.power.estimated);
          note.textContent = m.power.estimated
            ? 'Este servidor não expõe um sensor de potência. O valor é uma estimativa pela carga da CPU. Ajuste o consumo em repouso e o máximo em Configurações para aproximar da tomada.'
            : `Fonte: ${m.power.label}. ${/RAPL/.test(m.power.label) ? 'O RAPL mede só o processador e a memória, não a máquina inteira.' : ''}`;
        };
        if (store.last) stats(store.last);
        hooks.sample.push(stats);
        return () => { chart.destroy(); hooks.sample = hooks.sample.filter((f) => f !== stats); };
      },
    });
  }

  function openNetworkModal() {
    openModal({
      title: 'Rede por processo',
      subtitle: 'Taxas das conexões TCP e para onde cada processo está falando.',
      wide: true,
      html: `
        <div class="detail-top">
          <div class="scope"><canvas></canvas></div>
          <div class="stats" id="d-stats"></div>
        </div>
        <div class="toolbar">
          <label><input type="checkbox" id="d-local"> Incluir conexões locais (127.0.0.1)</label>
          <span class="muted" id="d-count"></span>
        </div>
        <div class="note" id="d-note" hidden></div>
        <div class="table-wrap"><table class="tbl">
          <thead><tr><th>Processo</th><th class="r">PID</th><th class="r">Upload</th><th class="r">Download</th><th class="r">Conexões</th><th>Destinos</th></tr></thead>
          <tbody id="d-body"></tbody></table></div>`,
      onOpen(body) {
        const chart = new LiveChart($('canvas', body), { series: [{ color: '--c-up' }, { color: '--c-down' }], window: 300, fmt: fmtRate, rowFn: (h) => [h.up, h.down] });
        chart.feed();
        const stats = (m) => {
          $('#d-stats', body).innerHTML = `
            <div><span class="k"><span style="color:var(--c-up)">●</span> Upload</span><strong>${fmtRate(m.net.up)}</strong></div>
            <div><span class="k"><span style="color:var(--c-down)">●</span> Download</span><strong>${fmtRate(m.net.down)}</strong></div>
            <div><span class="k">Interfaces</span><strong>${esc(m.net.nics.join(', ') || '—')}</strong></div>`;
        };
        if (store.last) stats(store.last);
        hooks.sample.push(stats);

        const expanded = new Set();
        const tbody = $('#d-body', body);
        let rows = [];
        const destLine = (d) => `<div><strong>${esc(d.host || d.ip)}:${d.port}</strong>${d.host ? `<span class="muted">${esc(d.ip)}</span>` : ''}
          <span>Upload ${fmtRate(d.up)}</span><span>Download ${fmtRate(d.down)}</span>
          <span class="muted">${plural(d.conns, 'conexão', 'conexões')}</span></div>`;
        const draw = () => {
          tbody.innerHTML = rows.map((r) => {
            const k = String(r.pid ?? r.name);
            const chips = r.dests.slice(0, 3).map((d) => `<span class="chip">${esc(d.host || d.ip)}<em>:${d.port}</em></span>`).join('');
            const more = r.dest_count > 3 ? `<span class="chip"><em>+${r.dest_count - 3}</em></span>` : '';
            const main = `<tr class="expandable" data-k="${esc(k)}" tabindex="0"><td class="name">${esc(r.name)}</td><td class="r">${r.pid ?? '—'}</td>
              <td class="r">${fmtRate(r.up)}</td><td class="r">${fmtRate(r.down)}</td><td class="r">${r.conns}</td>
              <td><div class="chips">${chips}${more}</div></td></tr>`;
            const sub = expanded.has(k) ? `<tr class="sub"><td colspan="6"><div class="dest-list">${r.dests.map(destLine).join('')}</div></td></tr>` : '';
            return main + sub;
          }).join('') || '<tr><td colspan="6" class="muted">Nenhuma conexão externa estabelecida agora.</td></tr>';
        };
        onActivate(tbody, 'tr.expandable', (tr) => {
          const k = tr.dataset.k;
          if (expanded.has(k)) expanded.delete(k); else expanded.add(k);
          draw();
        });

        const stop = poll(async () => {
          const data = await api(`/api/network/processes?local=${$('#d-local', body).checked}`);
          rows = data.rows;
          const note = $('#d-note', body);
          note.hidden = data.rates && data.tool;
          if (!data.tool) note.textContent = 'O comando ss não foi encontrado. Instale o pacote iproute2 para ver as taxas por processo; abaixo aparecem só os destinos.';
          else if (!data.rates) note.textContent = 'Não foi possível ler as taxas agora. Mostrando só os destinos.';
          setText($('#d-count', body), `${plural(rows.length, 'processo', 'processos')} com conexões`);
          draw();
        }, 2000);
        return () => { stop(); chart.destroy(); hooks.sample = hooks.sample.filter((f) => f !== stats); };
      },
    });
  }

  // ------------------------------------------------------------------------
  // Discos
  // ------------------------------------------------------------------------
  const ICON = {
    hdd: '<svg viewBox="0 0 48 48" aria-hidden="true"><rect x="5" y="9" width="38" height="30" rx="5" fill="none" stroke="currentColor" stroke-width="2.4"/><circle cx="21" cy="24" r="9" fill="none" stroke="currentColor" stroke-width="2.4"/><circle cx="21" cy="24" r="2.4" fill="currentColor"/><path d="M34 13l-5 14" stroke="currentColor" stroke-width="2.4" stroke-linecap="round"/><circle cx="37" cy="34" r="1.7" fill="currentColor"/></svg>',
    ssd: '<svg viewBox="0 0 48 48" aria-hidden="true"><rect x="6" y="8" width="36" height="32" rx="5" fill="none" stroke="currentColor" stroke-width="2.4"/><rect x="12" y="14" width="10" height="8" rx="1.6" fill="none" stroke="currentColor" stroke-width="2.2"/><rect x="26" y="14" width="10" height="8" rx="1.6" fill="none" stroke="currentColor" stroke-width="2.2"/><path d="M13 33h22M13 37h5M21 37h5M29 37h6" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/></svg>',
    nvme: '<svg viewBox="0 0 48 48" aria-hidden="true"><rect x="5" y="14" width="39" height="20" rx="3" fill="none" stroke="currentColor" stroke-width="2.4"/><path d="M5 19.5h4.5M5 24h4.5M5 28.5h4.5" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/><rect x="15" y="19" width="8" height="10" rx="1.6" fill="none" stroke="currentColor" stroke-width="2.2"/><rect x="27" y="19" width="8" height="10" rx="1.6" fill="none" stroke="currentColor" stroke-width="2.2"/><circle cx="40" cy="24" r="1.9" fill="currentColor"/></svg>',
    usb: '<svg viewBox="0 0 48 48" aria-hidden="true"><rect x="8" y="16" width="27" height="16" rx="4" fill="none" stroke="currentColor" stroke-width="2.4"/><rect x="35" y="19.5" width="8" height="9" rx="1.8" fill="none" stroke="currentColor" stroke-width="2.4"/><path d="M14 22h7M14 26h7" stroke="currentColor" stroke-width="2.2" stroke-linecap="round"/><circle cx="29" cy="24" r="1.7" fill="currentColor"/></svg>',
    virtual: '<svg viewBox="0 0 48 48" aria-hidden="true"><path d="M24 6l15 8.5v19L24 42 9 33.5v-19z" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linejoin="round"/><path d="M9 14.5l15 8.5 15-8.5M24 23v19" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linejoin="round"/></svg>',
    pool: '<svg viewBox="0 0 48 48" aria-hidden="true"><ellipse cx="24" cy="12" rx="15" ry="6" fill="none" stroke="currentColor" stroke-width="2.4"/><path d="M9 12v12c0 3.3 6.7 6 15 6s15-2.7 15-6V12M9 24v12c0 3.3 6.7 6 15 6s15-2.7 15-6V24" fill="none" stroke="currentColor" stroke-width="2.4"/></svg>',
  };

  const STATE_LABEL = { online: 'Saudável', degraded: 'Degradado', syncing: 'Sincronizando', faulty: 'Com falha', offline: 'Offline', unknown: 'Desconhecido' };
  const ROLE_LABEL = { raid: 'membro de RAID', zfs: 'membro de ZFS', lvm: 'volume físico LVM', luks: 'criptografada (LUKS)' };

  function levelLabel(p) {
    const l = p.level || '';
    if (p.type === 'zfs') {
      if (/^mirror/.test(l)) return l.replace('mirror', 'Espelho');
      if (/^raidz/.test(l)) return l.replace('raidz', 'RAID-Z');
      if (/^draid/.test(l)) return l.replace('draid', 'dRAID');
    }
    return l;
  }
  function poolStateText(p) {
    const base = STATE_LABEL[p.state] || p.state;
    return p.sync && p.sync.percent != null ? `${base} ${nf0.format(p.sync.percent)}%` : base;
  }
  const capClass = (ratio) => (ratio >= 0.95 ? 'full' : ratio >= 0.85 ? 'high' : '');

  function diskCard(d) {
    const pool = d.pools[0];
    const state = pool ? (pool.role === 'faulty' ? 'bad' : 'ok') : 'ok';
    const tags = [`<span class="tag kind">${esc(d.kind_label)}</span>`];
    if (d.temp != null) tags.push(`<span class="tag ${d.temp >= 55 ? 'hot' : ''}">${nf0.format(d.temp)} °C</span>`);
    if (d.health === 'ok') tags.push('<span class="tag good">SMART ok</span>');
    if (d.health === 'fail') tags.push('<span class="tag bad">SMART com falha</span>');
    if (d.removable) tags.push('<span class="tag">Removível</span>');
    if (pool && pool.role === 'faulty') tags.push('<span class="tag bad">Com falha no RAID</span>');
    if (pool && pool.role === 'spare') tags.push('<span class="tag">Reserva</span>');

    let usage;
    if (pool) {
      const names = d.pools.map((p) => p.id.split(':')[1]).join(', ');
      usage = `<div class="cap"><div class="bar"><i style="width:100%;opacity:.35"></i></div>
        <span class="sub member"><span>Membro de</span><b>${esc(names)}</b>${pool.vdev ? `<span>(${esc(pool.vdev)})</span>` : ''}</span></div>`;
    } else if (d.fs_total) {
      const r = d.fs_used / d.fs_total;
      usage = `<div class="cap"><div class="bar ${capClass(r)}"><i style="width:${(r * 100).toFixed(1)}%"></i></div>
        <span class="sub"><span><b>${fmtBytes(d.fs_used)}</b> usados</span><span>de ${fmtBytes(d.fs_total)}</span></span></div>`;
    } else {
      usage = '<div class="cap"><span class="sub">Sem sistema de arquivos montado</span></div>';
    }
    return `
      <div class="disk k-${esc(d.kind)}" role="button" tabindex="0" data-disk="${esc(d.id)}" data-state="${state}"
           aria-label="Disco ${esc(d.id)}, ${esc(d.kind_label)}, ${fmtBytes(d.size)}. Ver detalhes">
        <div class="disk-top">
          <span class="disk-ico">${ICON[d.kind] || ICON.hdd}</span>
          <span><span class="disk-name">${esc(d.id)}</span><br><span class="disk-model">${esc(d.model || d.path)}</span></span>
          <span class="disk-size">${fmtBytes(d.size)}</span>
        </div>
        <div class="tags">${tags.join('')}</div>
        ${usage}
        <div class="disk-io" data-io="${esc(d.id)}"><span>Leitura —</span><span>Escrita —</span></div>
      </div>`;
  }

  function poolGroup(p, members) {
    const ratio = p.total ? p.used / p.total : null;
    const cap = ratio != null
      ? `<div class="cap"><div class="bar ${capClass(ratio)}"><i style="width:${(ratio * 100).toFixed(1)}%"></i></div>
           <span class="sub"><span><b>${fmtBytes(p.used)}</b> usados</span><span>de ${fmtBytes(p.total)}</span></span></div>`
      : `<div class="cap"><span class="sub"><span>Capacidade</span><span><b>${fmtBytes(p.size)}</b></span></span></div>`;
    return `
      <section class="pool" data-pool-group="${esc(p.id)}">
        <svg class="links" aria-hidden="true"></svg>
        <div class="pool-head" role="button" tabindex="0" data-pool="${esc(p.id)}" aria-label="Pool ${esc(p.name)}. Ver detalhes">
          <span class="pool-ico">${ICON.pool}</span>
          <div>
            <div class="pool-title"><strong>${esc(p.name)}</strong><span class="badge">${esc(levelLabel(p))}</span><span class="state ${esc(p.state)}">${esc(poolStateText(p))}</span></div>
            <div class="pool-meta"><span>${esc(p.type_label)}</span><span>${plural(p.members.length, 'disco', 'discos')}</span>${p.mountpoint ? `<span>Montada em ${esc(p.mountpoint)}</span>` : ''}</div>
          </div>
          ${cap}
        </div>
        <div class="pool-members">${members.map(diskCard).join('')}</div>
      </section>`;
  }

  function layoutLinks() {
    $$('.pool').forEach((pool) => {
      const svg = $('.links', pool);
      const head = $('.pool-head', pool);
      const pr = pool.getBoundingClientRect();
      const hr = head.getBoundingClientRect();
      const x0 = hr.left + hr.width / 2 - pr.left;
      const y0 = hr.bottom - pr.top;
      svg.setAttribute('viewBox', `0 0 ${pr.width} ${pr.height}`);
      const syncing = pool.dataset.sync === '1';
      let out = `<circle class="node" cx="${x0}" cy="${y0}" r="4.5"/>`;
      $$('.disk', pool).forEach((el) => {
        const r = el.getBoundingClientRect();
        const x1 = r.left + r.width / 2 - pr.left;
        const y1 = r.top - pr.top;
        const ym = (y0 + y1) / 2;
        const cls = el.dataset.state === 'bad' ? 'link bad' : syncing ? 'link syncing' : 'link';
        out += `<path class="${cls}" d="M${x0},${y0} C${x0},${ym} ${x1},${ym} ${x1},${y1}"/><circle class="node" cx="${x1}" cy="${y1}" r="4.5"/>`;
      });
      svg.innerHTML = out;
    });
  }

  function renderInventory(inv, body) {
    if (inv.error) { body.innerHTML = `<div class="note warn">${esc(inv.error)}</div>`; return; }
    if (!inv.disks.length) { body.innerHTML = '<div class="note">Nenhum disco encontrado.</div>'; return; }
    const byId = new Map(inv.disks.map((d) => [d.id, d]));
    const placed = new Set();
    let html = '';
    inv.pools.forEach((p) => {
      const members = inv.disks.filter((d) => d.pools[0] && d.pools[0].id === p.id);
      members.forEach((d) => placed.add(d.id));
      html += poolGroup(p, members);
    });
    const loose = inv.disks.filter((d) => !placed.has(d.id) && byId.has(d.id));
    if (loose.length) {
      html += `${inv.pools.length ? '<h2 class="section-title">Discos avulsos</h2>' : ''}<div class="disk-grid">${loose.map(diskCard).join('')}</div>`;
    }
    body.innerHTML = html;
    $$('.pool', body).forEach((el) => {
      const p = inv.pools.find((x) => x.id === el.dataset.poolGroup);
      el.dataset.sync = p && p.state === 'syncing' ? '1' : '0';
    });
    layoutLinks();
  }

  function viewDisks(root) {
    root.innerHTML = `
      <div class="page-head"><p id="disks-sub">Lendo os discos do servidor…</p></div>
      <div class="disks-body" id="disks-body"><div class="skeleton"></div></div>`;
    const body = $('#disks-body', root);
    let inv = null;
    let signature = '';
    let ioEls = [];

    const updateIo = (m) => {
      ioEls.forEach((el) => {
        const v = m.dio && m.dio[el.dataset.io];
        el.innerHTML = v ? `<span>Leitura ${fmtRate(v[0])}</span><span>Escrita ${fmtRate(v[1])}</span>` : '<span>Leitura —</span><span>Escrita —</span>';
      });
    };
    hooks.sample.push(updateIo);

    const stop = poll(async () => {
      const data = await api('/api/disks');
      const sig = JSON.stringify(data, (k, v) => (k === 'ts' ? undefined : v));
      inv = data;
      if (sig !== signature) {
        signature = sig;
        renderInventory(data, body);
        ioEls = $$('[data-io]', body);
        if (store.last) updateIo(store.last);
        const pools = data.pools.length;
        setText($('#disks-sub', root), `${plural(data.disks.length, 'disco', 'discos')}${pools ? ` em ${plural(pools, 'pool', 'pools')} e avulsos` : ''}. A lista se atualiza sozinha quando você adiciona ou remove discos.`);
      }
    }, 5000);

    const ro = new ResizeObserver(() => layoutLinks());
    ro.observe(body);
    viewCleanup.push(() => { stop(); ro.disconnect(); });

    onActivate(body, '[data-disk]', (el) => { const d = inv.disks.find((x) => x.id === el.dataset.disk); if (d) openDiskModal(d); });
    onActivate(body, '[data-pool]', (el) => { const p = inv.pools.find((x) => x.id === el.dataset.pool); if (p) openPoolModal(p, inv); });
  }

  function kv(items) {
    return `<dl class="kv">${items.filter(Boolean).map(([k, v]) => `<dt>${esc(k)}</dt><dd>${v}</dd>`).join('')}</dl>`;
  }

  function openDiskModal(d) {
    const parts = d.partitions.map((p) => {
      const mounts = p.mounts.map((m) => `${esc(m.path)}${m.total ? ` (${fmtBytes(m.used)} de ${fmtBytes(m.total)})` : ''}`).join('<br>');
      const use = p.mounts[0] && p.mounts[0].total ? `${nf0.format((p.mounts[0].used / p.mounts[0].total) * 100)}%` : '—';
      return `<tr><td class="name">${esc(p.name)}</td><td class="r">${p.size ? fmtBytes(p.size) : 'disco inteiro'}</td>
        <td>${esc(p.fstype || '—')}${p.role ? `<span class="cmd">${esc(ROLE_LABEL[p.role] || p.role)}</span>` : ''}</td>
        <td>${esc(p.label || '—')}</td><td>${mounts || '—'}</td><td class="r">${use}</td></tr>`;
    }).join('');
    openModal({
      title: `Disco ${d.id}`,
      subtitle: `${d.kind_label}, ${fmtBytes(d.size)}`,
      wide: true,
      html: `
        ${kv([
          ['Caminho', esc(d.path)],
          ['Modelo', esc(d.model || '—')],
          ['Número de série', esc(d.serial || '—')],
          ['Interface', esc(d.iface || '—')],
          ['Temperatura', d.temp != null ? `${nf0.format(d.temp)} °C` : 'sem sensor'],
          ['Saúde (SMART)', d.health === 'ok' ? 'Aprovado' : d.health === 'fail' ? 'Com falha' : 'indisponível (instale o smartmontools)'],
          d.power_on_hours != null ? ['Tempo ligado', `${nf0.format(d.power_on_hours)} horas`] : null,
          d.pools.length ? ['Pools', d.pools.map((p) => esc(p.id.split(':')[1])).join(', ')] : null,
        ])}
        ${parts ? `<div class="table-wrap"><table class="tbl"><thead><tr><th>Partição</th><th class="r">Tamanho</th><th>Sistema de arquivos</th><th>Rótulo</th><th>Montagem</th><th class="r">Uso</th></tr></thead><tbody>${parts}</tbody></table></div>` : '<div class="note">Este disco não tem partições nem sistema de arquivos.</div>'}`,
    });
  }

  function openPoolModal(p, inv) {
    const roleOf = (d) => (d.pools.find((x) => x.id === p.id) || {}).role;
    const members = p.members.map((id) => inv.disks.find((d) => d.id === id)).filter(Boolean);
    const rows = members.map((d) => {
      const role = roleOf(d);
      const vdev = (d.pools.find((x) => x.id === p.id) || {}).vdev;
      return `<tr><td class="name">${esc(d.id)}</td><td>${esc(d.kind_label)}</td><td>${esc(d.model || '—')}</td>
        <td class="r">${fmtBytes(d.size)}</td><td>${vdev ? esc(vdev) : '—'}</td>
        <td>${role === 'faulty' ? '<span class="state faulty">Com falha</span>' : role === 'spare' ? 'Reserva' : '<span class="state">Ativo</span>'}</td></tr>`;
    }).join('');
    const sync = p.sync && p.sync.percent != null
      ? `<div class="note warn">${p.type === 'zfs' ? 'Verificação em andamento' : 'Sincronização em andamento'}: ${nf1.format(p.sync.percent)}%${p.sync.finish_min ? `, faltam cerca de ${nf0.format(p.sync.finish_min)} min` : ''}.</div>` : '';
    const usage = p.total
      ? `${fmtBytes(p.used)} usados de ${fmtBytes(p.total)} (${nf0.format((p.used / p.total) * 100)}%)`
      : `${fmtBytes(p.size)} (sem ponto de montagem)`;
    const poolBtn = p.mountpoint
      ? `<button type="button" class="btn primary" id="pool-open-files">Abrir arquivos desta pool</button>`
      : `<span class="muted">Esta pool não tem ponto de montagem no sistema.</span>`;
    const body = openModal({
      title: `Pool ${p.name}`,
      subtitle: `${p.type_label}, ${levelLabel(p)}`,
      wide: true,
      html: `
        ${kv([
          ['Estado', `<span class="state ${esc(p.state)}">${esc(poolStateText(p))}</span>`],
          ['Capacidade', usage],
          p.mountpoint ? ['Montada em', esc(p.mountpoint)] : null,
          ['Discos', plural(members.length, 'disco', 'discos')],
        ])}
        ${sync}
        <div class="table-wrap"><table class="tbl"><thead><tr><th>Disco</th><th>Tipo</th><th>Modelo</th><th class="r">Tamanho</th><th>Grupo</th><th>Situação</th></tr></thead><tbody>${rows}</tbody></table></div>
        <div class="toolbar">${poolBtn}</div>`,
    });
    const openBtn = $('#pool-open-files', body);
    if (openBtn) {
      openBtn.addEventListener('click', () => {
        closeModal();
        location.hash = `#/files?path=${encodeURIComponent(p.mountpoint)}`;
      });
    }
  }

  // ------------------------------------------------------------------------
  // Configurações e telas das próximas fases
  // ------------------------------------------------------------------------
  async function viewSettings(root) {
    root.innerHTML = '<div class="skeleton"></div>';
    let data;
    try { data = await api('/api/settings'); } catch (e) { root.innerHTML = `<div class="note warn">${esc(e.message)}</div>`; return; }
    const { settings, power } = data;
    root.innerHTML = `
      <section class="panel">
        <h2>Aparência</h2>
        <div class="theme-picks">${THEMES.map((t) => `<button type="button" class="theme-pick" data-t="${t.id}" aria-pressed="${currentTheme() === t.id}"><span class="swatch"></span><b>${t.label}</b></button>`).join('')}</div>
      </section>
      <section class="panel">
        <h2>Cor principal</h2>
        <p class="muted">Fica salva no usuário <b>${esc(store.user)}</b> e vale em qualquer navegador ou celular em que você entrar.</p>
        <div class="accent-picks" role="group" aria-label="Cor principal">
          ${ACCENTS.map((a) => `<button type="button" class="accent-btn" data-accent="${a.hex}" style="--sw:${a.hex}" aria-label="${a.label}" title="${a.label}"></button>`).join('')}
          <label class="accent-custom" title="Escolher outra cor"><input type="color" id="s-accent" value="#4aa8ff" aria-label="Outra cor"><span>Outra cor</span></label>
          <button type="button" class="btn ghost" id="s-accent-reset">Voltar ao padrão</button>
        </div>
      </section>
      <section class="panel">
        <h2>Consumo em watts</h2>
        <p>Fonte atual: <b>${esc(power ? power.label : 'ainda medindo')}</b></p>
        <p class="muted">Quando o servidor não tem sensor de potência, o painel estima o consumo pela carga da CPU: o consumo em repouso mais a diferença até o máximo, proporcional ao uso.</p>
        <div class="fields">
          <label class="field">Consumo em repouso (W)<input type="number" id="s-idle" min="0" step="0.5"></label>
          <label class="field">Consumo com a CPU a 100% (W)<input type="number" id="s-max" min="1" step="0.5"></label>
        </div>
      </section>
      <section class="panel">
        <h2>Rede</h2>
        <label><input type="checkbox" id="s-dns"> Mostrar o nome do host nos destinos (DNS reverso)</label>
      </section>
      <section class="panel">
        <h2>Leitor de fita LTO e CD/DVD</h2>
        <p class="muted">Adiciona a aba <b>Mídias</b> abaixo de Arquivos para detectar unidades de fita LTO (<code>/dev/nst*</code>) e gravadores/leitores de CD/DVD (<code>/dev/sr*</code>), ler/extrair e gravar mídias em segundo plano.</p>
        <label class="toggle-row"><input type="checkbox" id="s-beta-media"> <span>Ativar suporte beta a leitor de fita LTO e CD/DVD</span></label>
      </section>
      <section class="panel" id="s-infra-section" hidden></section>
      <section class="panel" id="s-update" hidden>
        <h2>Atualizações</h2>
        <p class="muted">A plataforma consulta o repositório do GitHub, baixa a versão nova e reinicia sozinha. Durante a atualização o painel fica fora do ar por alguns segundos.</p>
        <div class="update-version" id="s-update-info"><span class="muted">Consultando…</span></div>
        <div class="fields update-config">
          <label class="field">Repositório do GitHub
            <input type="text" id="s-update-repo" placeholder="dono/repositório" spellcheck="false" autocomplete="off">
          </label>
          <label class="field">Branch
            <input type="text" id="s-update-branch" placeholder="automática" spellcheck="false" autocomplete="off">
          </label>
          <label class="field">Verificar a cada (minutos; 0 = desligado)
            <input type="number" id="s-update-interval" min="0" max="10080" step="1">
          </label>
        </div>
        <label class="toggle-row update-autostart"><input type="checkbox" id="s-update-autoapply"> <span>Instalar atualizações automaticamente ao encontrar uma versão nova</span></label>
        <p class="muted" id="s-update-next"></p>
        <div class="fields">
          <button type="button" class="btn ghost" id="s-update-check">Verificar atualizações</button>
          <button type="button" class="btn primary" id="s-update-apply" hidden>Atualizar agora</button>
          <button type="button" class="btn ghost" id="s-update-save">Salvar atualizações</button>
        </div>
        <pre class="update-log" id="s-update-log" hidden></pre>
      </section>
      <button type="button" class="btn primary" id="s-save">Salvar configurações</button>`;
    // Se a API v1 não existir (backend Python), o painel permanece oculto.
    if (window.CDInfra?.mountSettings) window.CDInfra.mountSettings(root);
    $('#s-idle', root).value = settings.power_idle_w;
    $('#s-max', root).value = settings.power_max_w;
    $('#s-dns', root).checked = settings.resolve_dns;
    const betaEl = $('#s-beta-media', root);
    betaEl.checked = Boolean(settings.beta_media_drives);
    setBetaMedia(settings.beta_media_drives);
    betaEl.addEventListener('change', async () => {
      const wanted = betaEl.checked;
      try {
        const res = await api('/api/settings', {
          method: 'POST',
          body: JSON.stringify({ beta_media_drives: wanted }),
        });
        setBetaMedia(res.settings.beta_media_drives);
        toast(wanted ? 'Suporte beta ativado — aba Mídias adicionada abaixo de Arquivos.' : 'Suporte beta desativado.');
      } catch (e) {
        betaEl.checked = !wanted;
        toast(e.message, true);
      }
    });
    onActivate(root, '.theme-pick', (el) => setTheme(el.dataset.t));

    const markAccent = () => {
      $$('.accent-btn', root).forEach((b) => b.setAttribute('aria-pressed', String(b.dataset.accent === store.accent)));
      $('#s-accent', root).value = store.accent || '#4aa8ff';
    };
    const saveAccent = async (hex) => {
      const before = store.accent;
      applyAccent(hex);
      markAccent();
      try {
        await api('/api/preferences', { method: 'POST', body: JSON.stringify({ accent: hex }) });
        toast(hex ? 'Cor salva no seu usuário' : 'Cor padrão restaurada');
      } catch (e) {
        applyAccent(before);
        markAccent();
        toast(e.message, true);
      }
    };
    markAccent();
    onActivate(root, '.accent-btn', (el) => saveAccent(el.dataset.accent));
    $('#s-accent', root).addEventListener('input', (e) => { applyAccent(e.target.value); $$('.accent-btn', root).forEach((b) => b.setAttribute('aria-pressed', 'false')); });
    $('#s-accent', root).addEventListener('change', (e) => saveAccent(e.target.value));
    $('#s-accent-reset', root).addEventListener('click', () => saveAccent(null));
    $('#s-save', root).addEventListener('click', async () => {
      try {
        const res = await api('/api/settings', {
          method: 'POST',
          body: JSON.stringify({
            power_idle_w: Number($('#s-idle', root).value),
            power_max_w: Number($('#s-max', root).value),
            resolve_dns: $('#s-dns', root).checked,
            beta_media_drives: $('#s-beta-media', root).checked,
          }),
        });
        setBetaMedia(res.settings.beta_media_drives);
        toast('Configurações salvas');
      } catch (e) { toast(e.message, true); }
    });

    // --------------------------------------------------------------------
    // Atualizações (backend Rust; some graciosamente no backend Python)
    // --------------------------------------------------------------------
    const upd = {
      section: $('#s-update', root),
      info: $('#s-update-info', root),
      check: $('#s-update-check', root),
      apply: $('#s-update-apply', root),
      save: $('#s-update-save', root),
      log: $('#s-update-log', root),
      repo: $('#s-update-repo', root),
      branch: $('#s-update-branch', root),
      interval: $('#s-update-interval', root),
      autoapply: $('#s-update-autoapply', root),
      next: $('#s-update-next', root),
      poll: null,
    };
    const fmtQuando = (secs) => {
      try { return new Date(secs * 1000).toLocaleString('pt-BR'); } catch { return '—'; }
    };
    const aplicarConfigUpdate = (st) => {
      const cfg = (st && st.config) || {};
      if (cfg.repo != null) upd.repo.value = cfg.repo;
      if (cfg.branch != null) upd.branch.value = cfg.branch;
      if (cfg.auto_check_secs != null) upd.interval.value = Math.round(cfg.auto_check_secs / 60);
      upd.autoapply.checked = Boolean(cfg.auto_apply);
    };
    const targetRunning = (st, target) => Boolean(target && (
      st.current?.version?.replace(/^v/i, '') === target.replace(/^v/i, '')
      || (/^[a-f0-9]{7}$/i.test(target) && st.current?.sha?.startsWith(target))
    ));
    const renderUpdate = (st) => {
      const cur = st.current || {};
      const last = st.last_check || null;
      const job = st.job || null;
      const src = st.source || {};
      const sha = cur.sha && cur.sha !== 'desconhecido' ? `commit ${esc(cur.sha.slice(0, 7))}` : 'build sem git';
      const tags = [`<span class="update-tag">${esc(cur.branch || '—')} (${sha})</span>`];
      if (last) {
        if (last.error) {
          tags.push('<span class="update-tag">Falha ao verificar</span>');
        } else if (last.update_available && last.latest) {
          tags.push(`<span class="update-tag avail">Nova versão: ${esc(last.latest.version || '')}</span>`);
        } else {
          tags.push('<span class="update-tag ok">Em dia</span>');
        }
      }
      let html = `<b>Versão atual</b> <span>${esc(cur.version || '—')}</span> ${tags.join(' ')}`;
      const origemBranch = src.branch ? src.branch : 'automática';
      html += `<div class="muted">Origem: ${esc(src.repo || '—')} (branch ${esc(origemBranch)})</div>`;
      if (last && last.latest && !last.error) {
        const l = last.latest;
        const quando = last.at ? ` (verificação em ${fmtQuando(last.at)})` : '';
        if (l.kind === 'release') {
          html += `<div class="muted">Release ${esc(l.version || '')} publicada no GitHub${quando}</div>`;
          if (l.notes) html += `<div class="muted">${esc(String(l.notes).slice(0, 400))}</div>`;
        } else {
          const usada = l.branch || src.resolved_branch || origemBranch;
          html += `<div class="muted">Último commit da branch ${esc(usada)}: ${esc(l.notes || '')} (${esc(l.version || '')})${quando}</div>`;
        }
      }
      if (last && last.error) html += `<div class="muted">${esc(last.error)}</div>`;
      upd.info.innerHTML = html;
      const cfg = st.config || {};
      if (!cfg.auto_check_secs) {
        upd.next.textContent = 'Verificação automática desligada (0 minutos).';
      } else if (cfg.next_check) {
        const restante = cfg.next_check * 1000 - Date.now();
        upd.next.textContent = restante > 0
          ? `Próxima verificação automática: ${fmtQuando(cfg.next_check)}.`
          : 'Próxima verificação automática: pendente — o servidor consulta em instantes.';
      } else {
        upd.next.textContent = '';
      }
      upd.apply.hidden = !(last && last.update_available && (!job || job.status !== 'running'));
      if (job && job.status === 'running') {
        upd.log.hidden = false;
        let txt = job.steps.map((s) => `- ${s}`).join('\n');
        if (job.total) txt += `\n\nBaixando: ${fmtBytes(job.downloaded)} de ${fmtBytes(job.total)}`;
        else if (job.downloaded) txt += `\n\nBaixado: ${fmtBytes(job.downloaded)}`;
        upd.log.textContent = txt;
      } else if (job && job.status === 'failed') {
        upd.log.hidden = false;
        upd.log.innerHTML = job.steps.map((s) => `- ${esc(s)}`).join('\n') + `\n<span class="err">Erro: ${esc(job.error || 'Falha desconhecida')}</span>`;
      } else if (job && job.status === 'done') {
        upd.log.hidden = false;
        const message = targetRunning(st, job.target) ? 'Versão instalada em execução.' : 'Atualização aplicada. Aguardando a nova versão…';
        upd.log.innerHTML = job.steps.map((s) => `- ${esc(s)}`).join('\n') + `\n<span class="ok">${message}</span>`;
      }
      upd.check.disabled = Boolean(job && job.status === 'running');
      upd.apply.disabled = upd.check.disabled;
    };
    const esperarReiniciar = async (target) => {
      for (let i = 0; i < 60; i += 1) {
        await new Promise((r) => setTimeout(r, 2500));
        if (!root.isConnected) return;
        try {
          const response = await fetch('/api/update/status', { credentials: 'same-origin' });
          if (response.ok && targetRunning(await response.json(), target)) {
            location.reload();
            return;
          }
        } catch { /* servidor reiniciando */ }
      }
      toast('O painel não voltou após a atualização. Verifique o servidor.', true);
    };
    const pollJob = () => {
      clearInterval(upd.poll);
      upd.poll = setInterval(async () => {
        let st = null;
        try { st = await api('/api/update/status'); } catch { clearInterval(upd.poll); return; }
        renderUpdate(st);
        if (st.job && st.job.status === 'done') { clearInterval(upd.poll); esperarReiniciar(st.job.target); }
        if (st.job && st.job.status === 'failed') clearInterval(upd.poll);
      }, 1500);
    };
    viewCleanup.push(() => clearInterval(upd.poll));
    upd.save.addEventListener('click', async () => {
      const minutos = Number(upd.interval.value || 0);
      const secs = minutos > 0 ? Math.round(minutos * 60) : 0;
      upd.save.disabled = true;
      try {
        const res = await api('/api/update/config', {
          method: 'POST',
          body: JSON.stringify({
            repo: upd.repo.value.trim(),
            branch: upd.branch.value.trim(),
            auto_check_secs: secs,
            auto_apply: upd.autoapply.checked,
          }),
        });
        aplicarConfigUpdate(res.status);
        renderUpdate(res.status);
        toast('Configurações de atualização salvas');
      } catch (e) {
        toast(e.message, true);
      } finally {
        upd.save.disabled = false;
      }
    });
    upd.check.addEventListener('click', async () => {
      upd.check.disabled = true;
      upd.info.innerHTML = '<span class="muted">Verificando no GitHub…</span>';
      try { renderUpdate(await api('/api/update/check', { method: 'POST', body: '{}' })); }
      catch (e) {
        upd.info.innerHTML = `<span class="muted">${esc(e.message)}</span>`;
        upd.check.disabled = false;
      }
    });
    upd.apply.addEventListener('click', async () => {
      if (!confirm('Instalar a atualização agora? O painel será reiniciado.')) return;
      upd.apply.disabled = true;
      upd.check.disabled = true;
      upd.log.hidden = false;
      upd.log.textContent = 'Iniciando atualização…';
      try {
        renderUpdate(await api('/api/update/apply', { method: 'POST', body: '{}' }));
        pollJob();
      } catch (e) {
        upd.log.innerHTML = `<span class="err">Erro: ${esc(e.message)}</span>`;
        upd.check.disabled = false;
        upd.apply.disabled = false;
      }
    });
    try {
      const st = await api('/api/update/status');
      upd.section.hidden = false;
      aplicarConfigUpdate(st);
      renderUpdate(st);
      if (root.isConnected && st.job?.status === 'running') pollJob();
    } catch { /* backend Python: sem /api/update — seção permanece oculta */ }
  }

  // ------------------------------------------------------------------------
  // Gerenciador de arquivos (local, pools, SMB/FTP e transferências em 2º plano)
  // ------------------------------------------------------------------------
  function viewFiles(root, params) {
    let cwd = (params && params.get('path')) || store.home || '/';
    let entries = [];
    let selected = new Set();
    let clipboard = null; // {items: [...paths], op: 'copy'|'move'}
    let placesData = { home: store.home || '/', pools: [], disks: [], mounts: [] };
    let uploads = [];
    let serverJobs = [];
    let xferOpen = false;
    let xferTimer = null;
    let listing = null;

    root.innerHTML = `
      <div class="fm-layout">
        <aside class="fm-sidebar" id="fm-sidebar" aria-label="Locais e montagens">
          <div>
            <div class="fm-side-head">
              <span class="fm-sidebar-title">Locais</span>
              <button type="button" class="fm-side-add fm-sidebar-toggle" id="fm-sidebar-close">Fechar locais</button>
            </div>
            <ul class="fm-places" id="fm-places-sys"></ul>
          </div>
          <div>
            <div class="fm-side-head"><span class="fm-sidebar-title">Pools e discos</span></div>
            <ul class="fm-places" id="fm-places-disks"></ul>
          </div>
          <div>
            <div class="fm-side-head">
              <span class="fm-sidebar-title">Rede (SMB / FTP)</span>
              <button type="button" class="fm-side-add" id="fm-add-mount" title="Montar SMB ou FTP">+ Montar</button>
            </div>
            <ul class="fm-places" id="fm-places-mounts"></ul>
          </div>
        </aside>
        <div class="fm-main">
          <div class="fm-toolbar">
            <button type="button" class="fm-btn fm-sidebar-toggle" id="fm-sidebar-btn" title="Locais e rede" aria-label="Locais e rede" aria-controls="fm-sidebar" aria-expanded="false">
              <svg viewBox="0 0 20 20"><path d="M3 5h14M3 10h14M3 15h14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"/></svg>
            </button>
            <button type="button" class="fm-btn" id="fm-up" title="Pasta pai" aria-label="Subir um nível">
              <svg viewBox="0 0 20 20"><path d="M10 15V5M5 10l5-5 5 5" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/></svg>
            </button>
            <div class="fm-path-box">
              <input type="text" class="fm-path-input" id="fm-path-input" spellcheck="false" aria-label="Caminho atual"/>
            </div>
            <button type="button" class="fm-btn" id="fm-refresh" title="Atualizar" aria-label="Atualizar pasta">${actionIcon('refresh')}</button>
            <div class="fm-toolbar-sep"></div>
            <button type="button" class="fm-btn" id="fm-mkdir" title="Nova pasta" aria-label="Nova pasta">
              <svg viewBox="0 0 20 20"><path d="M3 5a2 2 0 0 1 2-2h3l2 2h7a2 2 0 0 1 2 2v7a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2zM10 9v4M8 11h4" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round"/></svg>
            </button>
            <button type="button" class="fm-btn" id="fm-upload-btn" title="Enviar arquivos" aria-label="Enviar arquivos">
              <svg viewBox="0 0 20 20"><path d="M10 14V4M5 9l5-5 5 5M4 16h12" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/></svg>
            </button>
            <input type="file" id="fm-upload-input" multiple hidden>
            <button type="button" class="fm-btn" id="fm-paste" title="Colar aqui (roda no servidor)" hidden>Colar</button>
            <button type="button" class="fm-btn" id="fm-xfer-btn" title="Transferências no servidor">
              Transferências <span class="fm-badge-count" id="fm-xfer-badge" hidden>0</span>
            </button>
            <span class="fm-status" id="fm-status" role="status"></span>
          </div>
          <div class="fm-sel-bar" id="fm-sel-bar" hidden>
            <span id="fm-sel-count"></span>
            <button type="button" class="fm-btn-sm" id="fm-sel-copy">Copiar</button>
            <button type="button" class="fm-btn-sm" id="fm-sel-cut">Recortar</button>
            <button type="button" class="fm-btn-sm primary" id="fm-sel-move-to">Mover / Copiar para…</button>
            <button type="button" class="fm-btn-sm danger" id="fm-sel-del">Excluir</button>
            <button type="button" class="fm-btn-sm" id="fm-sel-clear" aria-label="Limpar seleção">${actionIcon('close')}</button>
          </div>
          <div class="fm-entries" id="fm-entries" role="grid" aria-label="Arquivos e pastas">
            <div class="fm-loading">Carregando…</div>
          </div>
          <div class="fm-transfers" id="fm-transfers" hidden>
            <div class="fm-transfers-head">
              <span class="fm-transfers-title">Transferências (continuam no servidor mesmo se você fechar o navegador)</span>
              <button type="button" class="fm-btn-sm" id="fm-xfer-clear">Limpar concluídas</button>
            </div>
            <ul id="fm-transfer-list"></ul>
          </div>
        </div>
      </div>`;

    const sidebarEl = $('#fm-sidebar', root);
    const sidebarBtn = $('#fm-sidebar-btn', root);
    const entriesEl = $('#fm-entries', root);
    const pathInput = $('#fm-path-input', root);
    const statusEl = $('#fm-status', root);
    const selBar = $('#fm-sel-bar', root);
    const selCount = $('#fm-sel-count', root);
    const pasteBtn = $('#fm-paste', root);
    const xferBtn = $('#fm-xfer-btn', root);
    const xferBadge = $('#fm-xfer-badge', root);
    const transfersEl = $('#fm-transfers', root);
    const transferList = $('#fm-transfer-list', root);
    function setSidebar(open) {
      sidebarEl.classList.toggle('open', open);
      sidebarBtn.setAttribute('aria-expanded', String(open));
    }

    const placeIco = {
      home: '<svg viewBox="0 0 20 20"><circle cx="10" cy="7" r="3.5" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M3 18c0-3.9 3.1-7 7-7s7 3.1 7 7" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/></svg>',
      root: '<svg viewBox="0 0 20 20"><path d="M2 10L10 2l8 8v8H13v-5H7v5H2z" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round"/></svg>',
      dir: '<svg viewBox="0 0 20 20"><path d="M3 5a2 2 0 0 1 2-2h3l2 2h7a2 2 0 0 1 2 2v7a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round"/></svg>',
      pool: '<svg viewBox="0 0 20 20"><ellipse cx="10" cy="5.5" rx="6.5" ry="2.5" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M3.5 5.5v9c0 1.4 2.9 2.5 6.5 2.5s6.5-1.1 6.5-2.5v-9M3.5 10c0 1.4 2.9 2.5 6.5 2.5s6.5-1.1 6.5-2.5" fill="none" stroke="currentColor" stroke-width="1.6"/></svg>',
      net: '<svg viewBox="0 0 20 20"><rect x="3" y="3" width="14" height="5" rx="1.5" fill="none" stroke="currentColor" stroke-width="1.5"/><rect x="3" y="10" width="14" height="5" rx="1.5" fill="none" stroke="currentColor" stroke-width="1.5"/><path d="M10 15v3M5 18h10" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/></svg>',
    };

    function markActivePlace() {
      $$('.fm-place', root).forEach((b) => b.classList.toggle('active', b.dataset.path === cwd));
    }

    async function loadPlaces() {
      try {
        placesData = await api('/api/files/places');
      } catch {
        return;
      }
      const sysPlaces = [
        { name: 'Pasta pessoal', path: placesData.home || '/', ico: placeIco.home },
        { name: 'Raiz /', path: '/', ico: placeIco.root },
        { name: '/mnt', path: '/mnt', ico: placeIco.dir },
        { name: '/media', path: '/media', ico: placeIco.dir },
        { name: '/srv', path: '/srv', ico: placeIco.dir },
        { name: '/var', path: '/var', ico: placeIco.dir },
        { name: '/etc', path: '/etc', ico: placeIco.dir },
        { name: '/tmp', path: '/tmp', ico: placeIco.dir },
      ];
      $('#fm-places-sys', root).innerHTML = sysPlaces.map((p) =>
        `<li><button type="button" class="fm-place" data-path="${esc(p.path)}">${p.ico}<span>${esc(p.name)}</span></button></li>`
      ).join('');

      const diskItems = [
        ...(placesData.pools || []).map((p) => ({ name: p.name, sub: p.level, path: p.path })),
        ...(placesData.disks || []).map((d) => ({ name: d.name, sub: d.kind, path: d.path })),
      ];
      $('#fm-places-disks', root).innerHTML = diskItems.length
        ? diskItems.map((d) =>
          `<li><button type="button" class="fm-place" data-path="${esc(d.path)}" title="${esc(d.path)}">${placeIco.pool}<span>${esc(d.name)}</span><small>${esc(d.sub || '')}</small></button></li>`
        ).join('')
        : '<li class="fm-empty-side">Nenhuma pool montada</li>';

      const mounts = placesData.mounts || [];
      $('#fm-places-mounts', root).innerHTML = mounts.length
        ? mounts.map((m) => `
          <li class="fm-place-row">
            <button type="button" class="fm-place" data-path="${esc(m.path)}" data-mount-id="${esc(m.id)}" data-mounted="${m.mounted}" title="${esc(m.source)}">
              ${placeIco.net}<span>${esc(m.name)}</span><small>${esc(m.kind.toUpperCase())}</small>
            </button>
            ${m.external ? '' : `<button type="button" class="fm-mount-del" data-unmount="${esc(m.id)}" title="Desmontar / remover" aria-label="Remover ${esc(m.name)}">${actionIcon('close')}</button>`}
          </li>`).join('')
        : '<li class="fm-empty-side">Nenhum SMB/FTP montado</li>';

      markActivePlace();
    }

    async function navigate(path) {
      if (!root.isConnected) return;
      listing?.abort();
      const request = new AbortController();
      listing = request;
      cwd = path;
      pathInput.value = path;
      selected.clear();
      entries = [];
      setText(statusEl, '');
      updateSelBar();
      setSidebar(false);
      markActivePlace();
      entriesEl.innerHTML = '<div class="fm-loading">Carregando…</div>';

      try {
        const data = await api(`/api/files/list?path=${encodeURIComponent(path)}`, { signal: request.signal });
        if (request.signal.aborted) return;
        cwd = data.path || path;
        pathInput.value = cwd;
        markActivePlace();
        entries = data.entries || [];
        renderEntries();
        setText(statusEl, plural(entries.length, 'item', 'itens'));
      } catch (e) {
        if (!request.signal.aborted) entriesEl.innerHTML = `<div class="fm-err" role="alert">${esc(e.message)}</div>`;
      }
    }
    viewCleanup.push(() => listing?.abort());

    function fileIcon(e) {
      if (e.is_dir) return '<svg viewBox="0 0 20 20"><path d="M3 5a2 2 0 0 1 2-2h3l2 2h7a2 2 0 0 1 2 2v7a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z" fill="currentColor" opacity=".22" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round"/></svg>';
      const m = e.mime || '';
      if (m.startsWith('image/')) return '<svg viewBox="0 0 20 20"><rect x="2" y="4" width="16" height="12" rx="2" fill="none" stroke="currentColor" stroke-width="1.6"/><circle cx="7" cy="8.5" r="1.5" fill="currentColor"/><path d="M2 14l4-4 3 3 3-4 4 5" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round"/></svg>';
      if (m.startsWith('video/')) return '<svg viewBox="0 0 20 20"><rect x="2" y="4" width="12" height="12" rx="2" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M14 8l4-2v8l-4-2z" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round"/></svg>';
      if (m.startsWith('audio/')) return '<svg viewBox="0 0 20 20"><path d="M9 15a4 4 0 1 1 0-8v8zm0-8V5l7 2v2l-7 2" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round"/></svg>';
      if (m === 'application/pdf') return '<svg viewBox="0 0 20 20"><rect x="3" y="2" width="14" height="16" rx="2" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M6 8h8M6 11h8M6 14h5" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/></svg>';
      return '<svg viewBox="0 0 20 20"><path d="M4 2h8l4 4v12a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2z" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linejoin="round"/><path d="M12 2v4h4" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round"/></svg>';
    }

    function renderEntries() {
      if (!entries.length) {
        entriesEl.innerHTML = '<div class="fm-empty">Pasta vazia</div>';
        return;
      }
      entriesEl.innerHTML = entries.map((e) => {
        const size = e.is_dir ? '' : fmtBytes(e.size);
        const mtime = e.mtime ? new Date(e.mtime * 1000).toLocaleString('pt-BR') : '';
        const sel = selected.has(e.path);
        return `<div class="fm-row${sel ? ' sel' : ''}" role="row" data-path="${esc(e.path)}" data-isdir="${e.is_dir}" tabindex="0"
                     aria-label="${esc(e.name)}${e.is_dir ? ', pasta' : ''}" data-name="${esc(e.name)}">
          <div class="fm-check"><input type="checkbox" aria-label="Selecionar ${esc(e.name)}" ${sel ? 'checked' : ''}></div>
          <div class="fm-icon">${fileIcon(e)}</div>
          <div class="fm-name">${esc(e.name)}${e.is_link ? ` <span class="fm-link-badge" role="img" aria-label="Link simbólico" title="Link simbólico">${actionIcon('link')}</span>` : ''}</div>
          <div class="fm-size">${size}</div>
          <div class="fm-mtime">${mtime}</div>
          <div class="fm-actions">
            ${!e.is_dir ? `<button type="button" class="fm-action-btn" data-action="download" title="Baixar" aria-label="Baixar">${actionIcon('download')}</button>` : ''}
            ${!e.is_dir && e.viewable ? `<button type="button" class="fm-action-btn" data-action="view" title="Visualizar" aria-label="Visualizar">${actionIcon('view')}</button>` : ''}
            <button type="button" class="fm-action-btn" data-action="moveto" title="Mover ou copiar para…" aria-label="Mover ou copiar para…">${actionIcon('moveCopy')}</button>
            <button type="button" class="fm-action-btn" data-action="rename" title="Renomear" aria-label="Renomear">${actionIcon('rename')}</button>
            <button type="button" class="fm-action-btn danger" data-action="delete" title="Excluir" aria-label="Excluir">${actionIcon('delete')}</button>
          </div>
        </div>`;
      }).join('');

      $$('.fm-check input', entriesEl).forEach((cb) => {
        cb.addEventListener('change', (ev) => {
          ev.stopPropagation();
          const row = cb.closest('.fm-row');
          const p = row.dataset.path;
          if (cb.checked) selected.add(p); else selected.delete(p);
          row.classList.toggle('sel', cb.checked);
          updateSelBar();
        });
      });
    }

    function updateSelBar() {
      const n = selected.size;
      selBar.hidden = n === 0;
      setText(selCount, `${n} ${n === 1 ? 'selecionado' : 'selecionados'}`);
      pasteBtn.hidden = !clipboard;
      if (clipboard) pasteBtn.textContent = `Colar (${clipboard.items.length})`;
    }

    // ---- Cliques na lista ----
    entriesEl.addEventListener('click', (e) => {
      setSidebar(false);
      const btn = e.target.closest('[data-action]');
      if (btn) { e.stopPropagation(); handleAction(btn.dataset.action, btn.closest('.fm-row')); return; }
      const row = e.target.closest('.fm-row');
      if (!row || e.target.closest('.fm-check') || e.target.closest('.fm-actions')) return;
      if (row.dataset.isdir === 'true') navigate(row.dataset.path);
      else openFilePreview(row.dataset.path, row.dataset.name);
    });
    entriesEl.addEventListener('keydown', (e) => {
      if (e.key !== 'Enter' && e.key !== ' ') return;
      const row = e.target.closest('.fm-row');
      if (!row || e.target !== row) return;
      e.preventDefault();
      if (row.dataset.isdir === 'true') navigate(row.dataset.path);
      else openFilePreview(row.dataset.path, row.dataset.name);
    });

    async function handleAction(action, row) {
      const path = row?.dataset.path;
      const name = row?.dataset.name;
      if (action === 'download') {
        const a = document.createElement('a');
        a.href = `/api/files/download?path=${encodeURIComponent(path)}`;
        a.download = name;
        a.click();
      } else if (action === 'view') {
        openFilePreview(path, name);
      } else if (action === 'moveto') {
        openTransferModal([path]);
      } else if (action === 'rename') {
        const newName = prompt(`Renomear "${name}" para:`, name);
        if (!newName || newName === name) return;
        try {
          await api('/api/files/rename', { method: 'POST', body: JSON.stringify({ path, new_name: newName }) });
          toast('Renomeado.');
          navigate(cwd);
        } catch (err) { toast(err.message, true); }
      } else if (action === 'delete') {
        if (!confirm(`Excluir "${name}"? Isso não pode ser desfeito.`)) return;
        try {
          await api('/api/files/delete', { method: 'POST', body: JSON.stringify({ path }) });
          toast('Excluído.');
          navigate(cwd);
        } catch (err) { toast(err.message, true); }
      }
    }

    // ---- Transferências em segundo plano no servidor ----
    async function enqueueTransfer(op, sources, dstDir) {
      try {
        await api('/api/transfers', {
          method: 'POST',
          body: JSON.stringify({ op, sources, dst_dir: dstDir }),
        });
        toast(op === 'move' ? 'Movimentação iniciada no servidor.' : 'Cópia iniciada no servidor.');
        xferOpen = true;
        transfersEl.hidden = false;
        xferBtn.classList.add('active');
        refreshTransfers();
      } catch (err) {
        toast(err.message, true);
      }
    }

    function openTransferModal(sources, defaultOp = 'move') {
      const dests = [
        { label: 'Pasta pessoal', path: placesData.home || '/' },
        ...(placesData.pools || []).map((p) => ({ label: `Pool ${p.name} (${p.level})`, path: p.path })),
        ...(placesData.disks || []).map((d) => ({ label: `Disco ${d.name}`, path: d.path })),
        ...(placesData.mounts || []).map((m) => ({ label: `${m.name} (${m.kind.toUpperCase()})`, path: m.path })),
      ];
      const body = openModal({
        title: `Transferir ${plural(sources.length, 'item', 'itens')}`,
        subtitle: 'A transferência acontece direto no servidor e continua mesmo se você fechar o navegador.',
        html: `
          <div class="fields">
            <label class="field">Operação
              <select id="xf-op">
                <option value="move"${defaultOp === 'move' ? ' selected' : ''}>Mover (apaga da origem após copiar)</option>
                <option value="copy"${defaultOp === 'copy' ? ' selected' : ''}>Copiar (mantém na origem)</option>
              </select>
            </label>
            <label class="field">Caminho de destino
              <input type="text" id="xf-dst" value="${esc(cwd)}" spellcheck="false">
            </label>
          </div>
          <div>
            <p class="muted" style="margin-bottom:8px;">Ou escolha um destino rápido:</p>
            <div class="fm-dest-list">
              ${dests.map((d) => `<button type="button" class="fm-dest-pick" data-dst="${esc(d.path)}"><span>${esc(d.label)}</span><span class="muted">${esc(d.path)}</span></button>`).join('')}
            </div>
          </div>
          <div class="toolbar">
            <button type="button" class="btn primary" id="xf-go">Iniciar no servidor</button>
          </div>`,
      });
      $$('.fm-dest-pick', body).forEach((b) => {
        b.addEventListener('click', () => { $('#xf-dst', body).value = b.dataset.dst; });
      });
      $('#xf-go', body).addEventListener('click', async () => {
        const op = $('#xf-op', body).value;
        const dst = $('#xf-dst', body).value.trim();
        if (!dst) return;
        closeModal();
        await enqueueTransfer(op, sources, dst);
      });
    }

    let prevRunningIds = new Set();
    async function refreshTransfers() {
      try {
        const data = await api('/api/transfers');
        serverJobs = data.jobs || [];
      } catch {
        return;
      }
      const running = serverJobs.filter((j) => j.status === 'running' || j.status === 'queued');
      const runningIds = new Set(running.map((j) => j.id));
      const finishedOne = [...prevRunningIds].some((id) => !runningIds.has(id));
      prevRunningIds = runningIds;
      if (finishedOne) navigate(cwd);

      const activeCount = running.length + uploads.length;
      xferBadge.hidden = activeCount === 0;
      setText(xferBadge, String(activeCount));
      if (activeCount > 0 && !xferOpen) {
        // Abre automaticamente enquanto houver tarefa ativa
        transfersEl.hidden = false;
      }
      renderTransfers();
    }

    const JOB_STATUS = { queued: 'Na fila', running: 'Em andamento', done: 'Concluída', error: 'Erro', cancelled: 'Cancelada' };
    function renderTransfers() {
      const upHtml = uploads.map((u) => `
        <li class="fm-transfer ${u.state}">
          <div class="fm-tf-top">
            <span class="fm-tf-name">Enviando: ${esc(u.name)}</span>
            <span class="fm-tf-pct">${esc(u.label)}</span>
          </div>
          <div class="fm-tf-bar"><i style="width:${u.pct}%"></i></div>
        </li>`).join('');

      const jobHtml = serverJobs.map((j) => {
        const pct = j.bytes_total > 0 ? Math.min(100, Math.round((j.bytes_done / j.bytes_total) * 100)) : (j.status === 'done' ? 100 : 0);
        const cls = j.status === 'done' ? 'done' : (j.status === 'error' || j.status === 'cancelled') ? 'err' : '';
        const opLabel = j.op === 'move' ? 'Mover' : 'Copiar';
        const speed = j.speed_bps ? `, ${fmtRate(j.speed_bps)}` : '';
        const progressText = j.bytes_total ? `${fmtBytes(j.bytes_done)} / ${fmtBytes(j.bytes_total)} (${pct}%)${speed}` : (JOB_STATUS[j.status] || j.status);
        const active = j.status === 'running' || j.status === 'queued';
        return `
          <li class="fm-transfer ${cls}">
            <div class="fm-tf-top">
              <span class="fm-tf-name">${opLabel} ${esc(j.label)} para ${esc(j.dst_dir)}</span>
              <span class="fm-tf-pct">${esc(j.status === 'error' ? (j.error || 'Erro') : (JOB_STATUS[j.status] || j.status))}</span>
              ${active ? `<button type="button" class="fm-btn-sm danger" data-cancel-job="${esc(j.id)}">Cancelar</button>` : ''}
            </div>
            <div class="fm-tf-meta">
              <span>${esc(j.current_file || '')}</span>
              <span>${esc(progressText)}</span>
            </div>
            <div class="fm-tf-bar"><i style="width:${pct}%"></i></div>
          </li>`;
      }).join('');

      transferList.innerHTML = upHtml + jobHtml || '<li class="muted" style="font-size:13px;">Nenhuma transferência no momento.</li>';
      $$('[data-cancel-job]', transferList).forEach((b) => {
        b.addEventListener('click', async () => {
          try { await api(`/api/transfers/${encodeURIComponent(b.dataset.cancelJob)}/cancel`, { method: 'POST' }); refreshTransfers(); }
          catch (err) { toast(err.message, true); }
        });
      });
    }

    xferBtn.addEventListener('click', () => {
      xferOpen = !xferOpen;
      transfersEl.hidden = !xferOpen;
      xferBtn.classList.toggle('active', xferOpen);
      if (xferOpen) refreshTransfers();
    });
    $('#fm-xfer-clear', root).addEventListener('click', async () => {
      uploads = uploads.filter((u) => u.state === '');
      try { await api('/api/transfers', { method: 'DELETE' }); } catch { /* ignora */ }
      refreshTransfers();
    });

    // ---- Montar SMB / FTP ----
    function openMountModal() {
      const body = openModal({
        title: 'Montar compartilhamento de rede',
        subtitle: 'Acesse pastas de outros servidores via SMB (Windows/Samba) ou FTP.',
        html: `
          <div class="fields">
            <label class="field">Protocolo
              <select id="m-kind">
                <option value="smb">SMB / CIFS (Samba / Windows)</option>
                <option value="ftp">FTP / FTPS</option>
              </select>
            </label>
            <label class="field">Nome exibido
              <input type="text" id="m-name" placeholder="Ex.: NAS da sala">
            </label>
            <label class="field">Servidor (IP ou host)
              <input type="text" id="m-host" placeholder="192.168.1.50" required>
            </label>
            <label class="field" id="m-share-wrap">Compartilhamento
              <input type="text" id="m-share" placeholder="dados">
            </label>
            <label class="field">Porta (opcional)
              <input type="number" id="m-port" placeholder="445">
            </label>
            <label class="field">Usuário
              <input type="text" id="m-user" placeholder="usuario">
            </label>
            <label class="field">Senha
              <input type="password" id="m-pass" placeholder="••••••••">
            </label>
            <label class="field" id="m-domain-wrap">Domínio / Workgroup (opcional)
              <input type="text" id="m-domain" placeholder="WORKGROUP">
            </label>
            <label class="field" id="m-base-wrap" hidden>Pasta inicial (FTP)
              <input type="text" id="m-base" value="/">
            </label>
          </div>
          <label id="m-tls-wrap" hidden><input type="checkbox" id="m-tls"> Usar FTPS (TLS explícito)</label>
          <p class="form-error" id="m-err" role="alert"></p>
          <div class="toolbar">
            <button type="button" class="btn primary" id="m-submit">Conectar e montar</button>
          </div>`,
      });
      const kindEl = $('#m-kind', body);
      const syncFields = () => {
        const isFtp = kindEl.value === 'ftp';
        $('#m-share-wrap', body).hidden = isFtp;
        $('#m-domain-wrap', body).hidden = isFtp;
        $('#m-base-wrap', body).hidden = !isFtp;
        $('#m-tls-wrap', body).hidden = !isFtp;
        $('#m-port', body).placeholder = isFtp ? '21' : '445';
      };
      kindEl.addEventListener('change', syncFields);
      syncFields();

      $('#m-submit', body).addEventListener('click', async () => {
        const btn = $('#m-submit', body);
        const errEl = $('#m-err', body);
        errEl.textContent = '';
        btn.disabled = true;
        try {
          const res = await api('/api/files/mounts', {
            method: 'POST',
            body: JSON.stringify({
              kind: kindEl.value,
              name: $('#m-name', body).value,
              host: $('#m-host', body).value,
              share: $('#m-share', body).value,
              port: $('#m-port', body).value ? Number($('#m-port', body).value) : null,
              username: $('#m-user', body).value,
              password: $('#m-pass', body).value,
              domain: $('#m-domain', body).value,
              tls: $('#m-tls', body).checked,
              base_path: $('#m-base', body).value || '/',
            }),
          });
          closeModal();
          toast('Compartilhamento montado!');
          await loadPlaces();
          if (res.mount && res.mount.path) navigate(res.mount.path);
        } catch (err) {
          errEl.textContent = err.message;
        } finally {
          btn.disabled = false;
        }
      });
    }

    // ---- Barra de seleção & clipboard ----
    $('#fm-sel-copy', root).addEventListener('click', () => {
      clipboard = { items: [...selected], op: 'copy' };
      toast(`${clipboard.items.length} item(s) na área de transferência.`);
      updateSelBar();
    });
    $('#fm-sel-cut', root).addEventListener('click', () => {
      clipboard = { items: [...selected], op: 'move' };
      toast(`${clipboard.items.length} item(s) prontos para mover.`);
      updateSelBar();
    });
    $('#fm-sel-move-to', root).addEventListener('click', () => openTransferModal([...selected]));
    $('#fm-sel-del', root).addEventListener('click', async () => {
      const paths = [...selected];
      if (!paths.length || !confirm(`Excluir ${plural(paths.length, 'item', 'itens')}? Isso não pode ser desfeito.`)) return;
      const button = $('#fm-sel-del', root);
      button.disabled = true;
      const failures = [];
      for (const p of paths) {
        if (!root.isConnected) break;
        try { await api('/api/files/delete', { method: 'POST', body: JSON.stringify({ path: p }) }); }
        catch (e) { failures.push(e.message); }
      }
      button.disabled = false;
      if (!root.isConnected) return;
      if (failures.length) {
        toast(`${paths.length - failures.length} de ${paths.length} excluídos. ${failures[0]}`, true);
      } else {
        toast(`${plural(paths.length, 'item excluído', 'itens excluídos')}.`);
      }
      navigate(cwd);
    });
    $('#fm-sel-clear', root).addEventListener('click', () => {
      selected.clear();
      updateSelBar();
      renderEntries();
    });

    pasteBtn.addEventListener('click', async () => {
      if (!clipboard) return;
      const { op, items } = clipboard;
      clipboard = null;
      updateSelBar();
      await enqueueTransfer(op, items, cwd);
    });

    // ---- Controles da barra e sidebar ----
    const sidebarClose = $('#fm-sidebar-close', root);
    const closeSidebar = () => { setSidebar(false); sidebarBtn.focus(); };
    sidebarBtn.addEventListener('click', () => { setSidebar(true); sidebarClose.focus(); });
    sidebarClose.addEventListener('click', closeSidebar);
    sidebarEl.addEventListener('keydown', (event) => {
      if (event.key === 'Escape' && sidebarEl.classList.contains('open')) closeSidebar();
    });
    $('#fm-add-mount', root).addEventListener('click', openMountModal);
    $('#fm-refresh', root).addEventListener('click', () => navigate(cwd));
    $('#fm-mkdir', root).addEventListener('click', async () => {
      const name = prompt('Nome da nova pasta:');
      if (!name) return;
      try {
        await api('/api/files/mkdir', { method: 'POST', body: JSON.stringify({ path: cwd, name }) });
        toast('Pasta criada.');
        navigate(cwd);
      } catch (e) { toast(e.message, true); }
    });
    $('#fm-up', root).addEventListener('click', () => {
      if (cwd.startsWith('ftp://')) {
        const rest = cwd.slice(6);
        const slash = rest.indexOf('/');
        if (slash === -1) return;
        const id = rest.slice(0, slash);
        const rel = rest.slice(slash).replace(/\/+$/, '');
        const parent = rel.replace(/\/[^/]+$/, '') || '/';
        navigate(`ftp://${id}${parent}`);
        return;
      }
      navigate(cwd === '/' ? '/' : cwd.replace(/\/+$/, '').replace(/\/[^/]+$/, '') || '/');
    });
    pathInput.addEventListener('keydown', (e) => {
      if (e.key === 'Enter') navigate(pathInput.value.trim() || '/');
    });

    sidebarEl.addEventListener('click', async (e) => {
      const delBtn = e.target.closest('[data-unmount]');
      if (delBtn) {
        e.stopPropagation();
        const id = delBtn.dataset.unmount;
        if (!confirm('Desmontar e remover este compartilhamento?')) return;
        try {
          await api(`/api/files/mounts/${encodeURIComponent(id)}`, { method: 'DELETE' });
          toast('Compartilhamento removido.');
          loadPlaces();
        } catch (err) { toast(err.message, true); }
        return;
      }
      const placeBtn = e.target.closest('.fm-place');
      if (placeBtn) {
        if (placeBtn.dataset.mountId && placeBtn.dataset.mounted === 'false') {
          try {
            await api(`/api/files/mounts/${encodeURIComponent(placeBtn.dataset.mountId)}/remount`, { method: 'POST' });
            await loadPlaces();
          } catch (err) { toast(err.message, true); return; }
        }
        navigate(placeBtn.dataset.path);
      }
    });

    // ---- Upload ----
    const uploadInput = $('#fm-upload-input', root);
    $('#fm-upload-btn', root).addEventListener('click', () => uploadInput.click());
    async function runUploads(fileList) {
      const files = [...fileList];
      if (!files.length) return;
      const target = cwd;
      xferOpen = true;
      transfersEl.hidden = false;
      xferBtn.classList.add('active');
      for (const file of files) {
        if (!root.isConnected) break;
        const rec = { name: file.name, pct: 0, label: '0%', state: '' };
        uploads.unshift(rec);
        renderTransfers();
        try {
          await uploadFile(file, target, (pct) => {
            rec.pct = pct;
            rec.label = `${pct}%`;
            renderTransfers();
          });
          rec.pct = 100;
          rec.label = 'OK';
          rec.state = 'done';
          renderTransfers();
          toast(`${file.name} enviado.`);
        } catch (err) {
          rec.label = 'Falha';
          rec.state = 'err';
          renderTransfers();
          toast(`${file.name}: ${err.message}`, true);
        }
      }
      if (target === cwd) navigate(target);
    }
    uploadInput.addEventListener('change', async () => {
      await runUploads(uploadInput.files);
      uploadInput.value = '';
    });

    // Drag-and-drop upload
    entriesEl.addEventListener('dragover', (e) => { e.preventDefault(); });
    entriesEl.addEventListener('drop', (e) => {
      e.preventDefault();
      if (e.dataTransfer && e.dataTransfer.files && e.dataTransfer.files.length) runUploads(e.dataTransfer.files);
    });

    function uploadFile(file, dir, onProgress) {
      return new Promise((resolve, reject) => {
        const xhr = new XMLHttpRequest();
        const form = new FormData();
        form.append('file', file);
        xhr.open('POST', `/api/files/upload?path=${encodeURIComponent(dir)}`);
        xhr.withCredentials = true;
        xhr.upload.onprogress = (ev) => {
          if (ev.lengthComputable) onProgress(Math.round((ev.loaded / ev.total) * 100));
        };
        xhr.onload = () => {
          if (xhr.status >= 200 && xhr.status < 300) resolve();
          else {
            try { reject(new Error(JSON.parse(xhr.responseText).detail || `Erro ${xhr.status}`)); }
            catch { reject(new Error(`Erro ${xhr.status}`)); }
          }
        };
        xhr.onerror = () => reject(new Error('Falha na rede'));
        xhr.send(form);
      });
    }

    // ---- Preview de arquivo ----
    function openFilePreview(path, name) {
      const mime = (entries.find((e) => e.path === path) || {}).mime || '';
      const viewUrl = `/api/files/view?path=${encodeURIComponent(path)}`;
      const isText = mime.startsWith('text/') || mime === 'application/json' || mime === 'application/xml' || mime === 'application/javascript';
      let content;
      if (mime.startsWith('image/')) {
        content = `<div class="fm-preview-wrap"><img src="${viewUrl}" alt="${esc(name)}" style="max-width:100%;max-height:70vh;border-radius:8px;"></div>`;
      } else if (mime.startsWith('video/')) {
        content = `<div class="fm-preview-wrap"><video controls style="max-width:100%;max-height:70vh;"><source src="${viewUrl}"></video></div>`;
      } else if (mime.startsWith('audio/')) {
        content = `<div class="fm-preview-wrap"><audio controls><source src="${viewUrl}"></audio></div>`;
      } else if (mime === 'application/pdf') {
        content = `<iframe src="${viewUrl}" style="width:100%;height:70vh;border:0;border-radius:8px;"></iframe>`;
      } else if (isText) {
        content = '<pre class="fm-code-preview" id="fm-code-pre">Carregando…</pre>';
      } else {
        content = '<div class="fm-preview-wrap muted">Este tipo de arquivo não pode ser visualizado no navegador.</div>';
      }
      openModal({
        title: name,
        subtitle: mime || 'arquivo',
        wide: true,
        html: `${content}
          <div class="toolbar">
            <a class="btn primary" href="/api/files/download?path=${encodeURIComponent(path)}" download="${esc(name)}">Baixar</a>
            <button type="button" class="btn" id="fm-pv-move">Mover / Copiar para…</button>
          </div>`,
      });
      const pvMove = $('#fm-pv-move');
      if (pvMove) pvMove.addEventListener('click', () => openTransferModal([path]));
      if (isText) {
        fetch(viewUrl, { credentials: 'same-origin' })
          .then((r) => r.text())
          .then((txt) => { const el = $('#fm-code-pre'); if (el) el.textContent = txt.slice(0, 1_000_000); })
          .catch(() => {});
      }
    }

    // ---- Inicialização ----
    loadPlaces();
    navigate(cwd);
    refreshTransfers();
    xferTimer = setInterval(refreshTransfers, 1500);
    viewCleanup.push(() => {
      clearInterval(xferTimer);
      entries = [];
      selected.clear();
      clipboard = null;
    });
  }

  // ------------------------------------------------------------------------
  // Terminal (emulador VT100/ANSI em JS puro + múltiplas abas)
  // ------------------------------------------------------------------------
  const ANSI_16 = [
    '#1c2028', '#ff6b7a', '#38d49a', '#ffb64a', '#4aa8ff', '#c678dd', '#36d6c0', '#dbe4f0',
    '#5c667a', '#ff8e99', '#5ee6b3', '#ffd078', '#7ac2ff', '#dd9ff0', '#6ee8d7', '#ffffff',
  ];
  function ansi256Color(n) {
    if (n < 16) return ANSI_16[n];
    if (n < 232) {
      const i = n - 16;
      const r = Math.floor(i / 36);
      const g = Math.floor((i % 36) / 6);
      const b = i % 6;
      const v = (x) => (x ? x * 40 + 55 : 0);
      return `rgb(${v(r)},${v(g)},${v(b)})`;
    }
    const g = (n - 232) * 10 + 8;
    return `rgb(${g},${g},${g})`;
  }

  class AnsiScreen {
    constructor(cols = 80, rows = 24) {
      this.cols = cols;
      this.rows = rows;
      this.scrollback = [];
      this.altMode = false;
      this.savedPrimary = null;
      this.resetGrid();
      this.state = 0; // 0=normal, 1=ESC, 2=CSI, 3=OSC
      this.csi = '';
      this.oscEsc = false;
    }

    emptyCell() { return { c: ' ', fg: null, bg: null, b: false, d: false }; }
    blankRow() { return Array.from({ length: this.cols }, () => this.emptyCell()); }

    resetGrid() {
      this.grid = Array.from({ length: this.rows }, () => this.blankRow());
      this.r = 0;
      this.c = 0;
      this.savedCursor = [0, 0];
      this.attr = { fg: null, bg: null, b: false, d: false };
      this.top = 0;
      this.bot = this.rows - 1;
    }

    resize(cols, rows) {
      cols = Math.max(20, cols);
      rows = Math.max(6, rows);
      if (cols === this.cols && rows === this.rows) return;
      this.cols = cols;
      this.rows = rows;
      while (this.grid.length < rows) this.grid.push(this.blankRow());
      if (this.grid.length > rows) {
        const extra = this.grid.length - rows;
        if (!this.altMode) {
          for (let i = 0; i < extra && this.r >= rows; i += 1) {
            this.scrollback.push(this.grid.shift());
            this.r -= 1;
          }
        }
        this.grid.length = rows;
      }
      this.grid.forEach((row) => {
        while (row.length < cols) row.push(this.emptyCell());
        if (row.length > cols) row.length = cols;
      });
      this.r = clamp(this.r, 0, rows - 1);
      this.c = clamp(this.c, 0, cols - 1);
      this.top = 0;
      this.bot = rows - 1;
    }

    scrollUp(lines = 1) {
      for (let i = 0; i < lines; i += 1) {
        const removed = this.grid.splice(this.top, 1)[0];
        if (!this.altMode && this.top === 0) {
          this.scrollback.push(removed);
          if (this.scrollback.length > 800) this.scrollback.shift();
        }
        this.grid.splice(this.bot, 0, this.blankRow());
      }
    }

    scrollDown(lines = 1) {
      for (let i = 0; i < lines; i += 1) {
        this.grid.splice(this.bot, 1);
        this.grid.splice(this.top, 0, this.blankRow());
      }
    }

    lf() {
      if (this.r === this.bot) this.scrollUp(1);
      else if (this.r < this.rows - 1) this.r += 1;
    }

    putChar(ch) {
      if (this.c >= this.cols) {
        this.c = 0;
        this.lf();
      }
      this.grid[this.r][this.c] = { c: ch, fg: this.attr.fg, bg: this.attr.bg, b: this.attr.b, d: this.attr.d };
      this.c += 1;
    }

    feed(str) {
      for (let i = 0; i < str.length; i += 1) {
        const ch = str[i];
        const code = ch.charCodeAt(0);
        if (this.state === 3) { // OSC
          if (code === 7 || (this.oscEsc && ch === '\\')) { this.state = 0; this.oscEsc = false; }
          else this.oscEsc = (code === 27);
          continue;
        }
        if (this.state === 1) { // ESC
          if (ch === '[') { this.state = 2; this.csi = ''; }
          else if (ch === ']') { this.state = 3; this.oscEsc = false; }
          else if (ch === 'M') { if (this.r === this.top) this.scrollDown(1); else if (this.r > 0) this.r -= 1; this.state = 0; }
          else if (ch === '7') { this.savedCursor = [this.r, this.c]; this.state = 0; }
          else if (ch === '8') { [this.r, this.c] = this.savedCursor; this.state = 0; }
          else if (ch === '(' || ch === ')') { i += 1; this.state = 0; }
          else this.state = 0;
          continue;
        }
        if (this.state === 2) { // CSI
          if (code >= 0x40 && code <= 0x7e) {
            this.execCsi(this.csi, ch);
            this.state = 0;
          } else {
            this.csi += ch;
          }
          continue;
        }
        if (code === 27) { this.state = 1; }
        else if (ch === '\r') { this.c = 0; }
        else if (ch === '\n' || code === 11 || code === 12) { this.lf(); }
        else if (ch === '\b') { if (this.c > 0) this.c -= 1; }
        else if (ch === '\t') { this.c = Math.min(this.cols - 1, (Math.floor(this.c / 8) + 1) * 8); }
        else if (code >= 32) { this.putChar(ch); }
      }
    }

    execCsi(raw, cmd) {
      const priv = raw.startsWith('?') || raw.startsWith('>');
      const clean = priv ? raw.slice(1) : raw;
      const args = clean ? clean.split(';').map((x) => (x === '' ? 0 : parseInt(x, 10) || 0)) : [];
      const p1 = (def = 1) => (args[0] || def);

      if (priv) {
        if ((cmd === 'h' || cmd === 'l') && (args.includes(1049) || args.includes(47))) {
          const enter = cmd === 'h';
          if (enter && !this.altMode) {
            this.savedPrimary = { grid: this.grid, r: this.r, c: this.c, top: this.top, bot: this.bot };
            this.altMode = true;
            this.resetGrid();
          } else if (!enter && this.altMode && this.savedPrimary) {
            Object.assign(this, this.savedPrimary);
            this.savedPrimary = null;
            this.altMode = false;
          }
        }
        return;
      }

      switch (cmd) {
        case 'm': this.execSgr(args.length ? args : [0]); break;
        case 'A': this.r = Math.max(this.top, this.r - p1(1)); break;
        case 'B': this.r = Math.min(this.bot, this.r + p1(1)); break;
        case 'C': this.c = Math.min(this.cols - 1, this.c + p1(1)); break;
        case 'D': this.c = Math.max(0, this.c - p1(1)); break;
        case 'E': this.r = Math.min(this.bot, this.r + p1(1)); this.c = 0; break;
        case 'F': this.r = Math.max(this.top, this.r - p1(1)); this.c = 0; break;
        case 'G': this.c = clamp((args[0] || 1) - 1, 0, this.cols - 1); break;
        case 'H': case 'f':
          this.r = clamp((args[0] || 1) - 1, 0, this.rows - 1);
          this.c = clamp((args[1] || 1) - 1, 0, this.cols - 1);
          break;
        case 'J': {
          const mode = args[0] || 0;
          if (mode === 2 || mode === 3) {
            if (mode === 3) this.scrollback = [];
            this.grid = Array.from({ length: this.rows }, () => this.blankRow());
          } else if (mode === 0) {
            for (let x = this.c; x < this.cols; x += 1) this.grid[this.r][x] = this.emptyCell();
            for (let y = this.r + 1; y < this.rows; y += 1) this.grid[y] = this.blankRow();
          } else if (mode === 1) {
            for (let y = 0; y < this.r; y += 1) this.grid[y] = this.blankRow();
            for (let x = 0; x <= this.c; x += 1) this.grid[this.r][x] = this.emptyCell();
          }
          break;
        }
        case 'K': {
          const mode = args[0] || 0;
          const row = this.grid[this.r];
          if (mode === 0) for (let x = this.c; x < this.cols; x += 1) row[x] = this.emptyCell();
          else if (mode === 1) for (let x = 0; x <= this.c; x += 1) row[x] = this.emptyCell();
          else if (mode === 2) this.grid[this.r] = this.blankRow();
          break;
        }
        case 'P': {
          const n = p1(1);
          const row = this.grid[this.r];
          row.splice(this.c, n);
          while (row.length < this.cols) row.push(this.emptyCell());
          break;
        }
        case '@': {
          const n = p1(1);
          const row = this.grid[this.r];
          for (let i = 0; i < n; i += 1) row.splice(this.c, 0, this.emptyCell());
          row.length = this.cols;
          break;
        }
        case 'L': for (let i = 0; i < p1(1); i += 1) { this.grid.splice(this.bot, 1); this.grid.splice(this.r, 0, this.blankRow()); } break;
        case 'M': for (let i = 0; i < p1(1); i += 1) { this.grid.splice(this.r, 1); this.grid.splice(this.bot, 0, this.blankRow()); } break;
        case 'r':
          this.top = clamp((args[0] || 1) - 1, 0, this.rows - 1);
          this.bot = clamp((args[1] || this.rows) - 1, this.top, this.rows - 1);
          this.r = 0; this.c = 0;
          break;
        case 's': this.savedCursor = [this.r, this.c]; break;
        case 'u': [this.r, this.c] = this.savedCursor; break;
        default: break;
      }
    }

    execSgr(codes) {
      for (let i = 0; i < codes.length; i += 1) {
        const c = codes[i];
        if (c === 0) this.attr = { fg: null, bg: null, b: false, d: false };
        else if (c === 1) this.attr.b = true;
        else if (c === 2) this.attr.d = true;
        else if (c === 22) { this.attr.b = false; this.attr.d = false; }
        else if (c >= 30 && c <= 37) this.attr.fg = ANSI_16[c - 30];
        else if (c === 39) this.attr.fg = null;
        else if (c >= 40 && c <= 47) this.attr.bg = ANSI_16[c - 40];
        else if (c === 49) this.attr.bg = null;
        else if (c >= 90 && c <= 97) this.attr.fg = ANSI_16[c - 90 + 8];
        else if (c >= 100 && c <= 107) this.attr.bg = ANSI_16[c - 100 + 8];
        else if (c === 38 || c === 48) {
          const isFg = c === 38;
          if (codes[i + 1] === 5 && i + 2 < codes.length) {
            const col = ansi256Color(codes[i + 2]);
            if (isFg) this.attr.fg = col; else this.attr.bg = col;
            i += 2;
          } else if (codes[i + 1] === 2 && i + 4 < codes.length) {
            const col = `rgb(${codes[i + 2]},${codes[i + 3]},${codes[i + 4]})`;
            if (isFg) this.attr.fg = col; else this.attr.bg = col;
            i += 4;
          }
        }
      }
    }

    renderHtml() {
      const rows = this.altMode ? this.grid : this.scrollback.concat(this.grid);
      const curRow = (this.altMode ? 0 : this.scrollback.length) + this.r;
      const curCol = this.c;

      return rows.map((row, ri) => {
        const isCurRow = ri === curRow;
        let lastEnd = row.length;
        while (lastEnd > 0 && row[lastEnd - 1].c === ' ' && !row[lastEnd - 1].bg && !(isCurRow && lastEnd - 1 === curCol)) {
          lastEnd -= 1;
        }
        if (isCurRow && curCol >= lastEnd) lastEnd = Math.min(row.length, curCol + 1);
        let html = '';
        let openStyle = '';
        for (let ci = 0; ci < lastEnd; ci += 1) {
          const cell = row[ci];
          const isCur = isCurRow && ci === curCol;
          let st = '';
          if (cell.fg) st += `color:${cell.fg};`;
          if (cell.bg) st += `background:${cell.bg};`;
          if (cell.b) st += 'font-weight:700;';
          if (cell.d) st += 'opacity:0.65;';
          if (isCur) {
            if (openStyle) { html += '</span>'; openStyle = ''; }
            html += `<span class="term-cursor">${esc(cell.c)}</span>`;
          } else {
            if (st !== openStyle) {
              if (openStyle) html += '</span>';
              if (st) html += `<span style="${st}">`;
              openStyle = st;
            }
            html += esc(cell.c);
          }
        }
        if (openStyle) html += '</span>';
        return `<div class="term-line">${html || '&nbsp;'}</div>`;
      }).join('');
    }
  }

  function viewTerminal(root) {
    root.innerHTML = `
      <div class="term-layout">
        <div class="term-tabbar" id="term-tabbar">
          <button type="button" class="term-newtab" id="term-newtab" title="Nova aba (Ctrl+Shift+T)" aria-label="Nova aba de terminal">
            <svg viewBox="0 0 20 20"><path d="M10 4v12M4 10h12" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round"/></svg>
          </button>
        </div>
        <div class="term-panes" id="term-panes"></div>
      </div>`;

    const tabbar = $('#term-tabbar', root);
    const panes = $('#term-panes', root);
    let tabs = [];
    let activeTab = null;
    let tabSeq = 0;

    function measureColsRows(screenEl) {
      const probe = document.createElement('span');
      probe.textContent = 'MMMMMMMMMM';
      probe.style.cssText = 'position:absolute;visibility:hidden;white-space:pre;';
      screenEl.append(probe);
      const cw = probe.getBoundingClientRect().width / 10 || 8.4;
      const ch = probe.getBoundingClientRect().height || 20;
      probe.remove();
      const cs = getComputedStyle(screenEl);
      const w = screenEl.clientWidth - parseFloat(cs.paddingLeft) - parseFloat(cs.paddingRight);
      const h = screenEl.clientHeight - parseFloat(cs.paddingTop) - parseFloat(cs.paddingBottom);
      return {
        cols: Math.max(30, Math.floor(w / cw)),
        rows: Math.max(8, Math.floor(h / ch)),
      };
    }

    function createTab() {
      tabSeq += 1;
      const id = Date.now() + tabSeq;
      const btn = document.createElement('button');
      btn.type = 'button';
      btn.className = 'term-tab';
      btn.dataset.id = String(id);
      btn.innerHTML = `Terminal ${tabSeq}<span class="term-tab-close" data-close="${id}" title="Fechar aba">${actionIcon('close')}</span>`;
      tabbar.insertBefore(btn, $('#term-newtab', root));

      const pane = document.createElement('div');
      pane.className = 'term-pane';
      pane.dataset.id = String(id);
      pane.innerHTML = `
        <div class="term-screen" id="term-screen-${id}" tabindex="0" aria-label="Saída do terminal"></div>
        <textarea class="term-capture" id="term-cap-${id}" spellcheck="false" autocomplete="off" autocorrect="off" autocapitalize="none" aria-label="Entrada do terminal"></textarea>
        <div class="term-keys" aria-label="Teclas de atalho">
          <button type="button" data-key="esc">Esc</button>
          <button type="button" data-key="tab">Tab</button>
          <button type="button" data-key="ctrl-c">Ctrl+C</button>
          <button type="button" data-key="ctrl-d">Ctrl+D</button>
          <button type="button" data-key="ctrl-l">Ctrl+L</button>
          <button type="button" data-key="up">↑</button>
          <button type="button" data-key="down">↓</button>
          <button type="button" data-key="left">←</button>
          <button type="button" data-key="right">→</button>
        </div>
        <div class="term-connecting" id="term-conn-${id}">
          <div class="term-conn-inner">
            <div class="term-spinner"></div>
            <span>Conectando ao shell…</span>
          </div>
        </div>`;
      panes.append(pane);

      const screenEl = $(`#term-screen-${id}`, pane);
      const capEl = $(`#term-cap-${id}`, pane);
      const connEl = $(`#term-conn-${id}`, pane);
      const emu = new AnsiScreen(80, 24);
      let dead = false;
      let renderScheduled = false;

      const scheduleRender = () => {
        if (renderScheduled) return;
        renderScheduled = true;
        requestAnimationFrame(() => {
          renderScheduled = false;
          screenEl.innerHTML = emu.renderHtml();
          screenEl.scrollTop = screenEl.scrollHeight;
        });
      };

      const proto = location.protocol === 'https:' ? 'wss' : 'ws';
      const ws = new WebSocket(`${proto}://${location.host}/ws/terminal`);

      const sendData = (data) => {
        if (!dead && ws.readyState === 1 && data) {
          ws.send(JSON.stringify({ t: 'd', data }));
        }
      };

      const syncSize = () => {
        if (pane.hidden) return;
        const { cols, rows } = measureColsRows(screenEl);
        emu.resize(cols, rows);
        scheduleRender();
        if (ws.readyState === 1) ws.send(JSON.stringify({ t: 'resize', cols, rows }));
      };

      const ro = new ResizeObserver(() => syncSize());
      ro.observe(screenEl);

      ws.onopen = () => {
        connEl.hidden = true;
        syncSize();
      };

      ws.onmessage = (ev) => {
        const msg = JSON.parse(ev.data);
        if (msg.t === 'err') {
          connEl.hidden = true;
          emu.feed(`\x1b[31m${msg.msg}\x1b[0m\r\n`);
          scheduleRender();
        } else if (msg.t === 'exit') {
          dead = true;
          emu.feed(`\r\n\x1b[33m[Sessão encerrada com código ${msg.code}]\x1b[0m\r\n`);
          scheduleRender();
          btn.classList.add('dead');
        } else if (msg.t === 'd') {
          connEl.hidden = true;
          emu.feed(msg.data);
          scheduleRender();
        }
      };

      ws.onclose = () => {
        connEl.hidden = true;
        if (!dead) {
          dead = true;
          emu.feed('\r\n\x1b[31m[Conexão encerrada]\x1b[0m\r\n');
          scheduleRender();
          btn.classList.add('dead');
        }
      };

      const SPECIAL_KEYS = {
        Enter: '\r', Backspace: '\x7f', Tab: '\t', Escape: '\x1b',
        ArrowUp: '\x1b[A', ArrowDown: '\x1b[B', ArrowRight: '\x1b[C', ArrowLeft: '\x1b[D',
        Home: '\x1b[H', End: '\x1b[F', PageUp: '\x1b[5~', PageDown: '\x1b[6~',
        Insert: '\x1b[2~', Delete: '\x1b[3~',
      };

      capEl.addEventListener('keydown', (e) => {
        if (e.ctrlKey && e.shiftKey && e.key.toUpperCase() === 'T') return;
        if (e.ctrlKey && e.shiftKey && e.key.toUpperCase() === 'C') return;
        if (e.ctrlKey && !e.shiftKey && e.key.toLowerCase() === 'c') {
          const sel = window.getSelection();
          if (sel && !sel.isCollapsed && screenEl.contains(sel.anchorNode)) return;
        }
        if (e.ctrlKey && !e.altKey && e.key.length === 1) {
          const code = e.key.toUpperCase().charCodeAt(0) - 64;
          if (code >= 1 && code <= 26) {
            e.preventDefault();
            sendData(String.fromCharCode(code));
            return;
          }
        }
        const seq = SPECIAL_KEYS[e.key];
        if (seq) {
          e.preventDefault();
          sendData(seq);
        }
      });

      capEl.addEventListener('input', () => {
        const val = capEl.value;
        if (val) {
          sendData(val);
          capEl.value = '';
        }
      });

      capEl.addEventListener('paste', (e) => {
        const text = e.clipboardData?.getData('text');
        if (text) {
          e.preventDefault();
          sendData(text);
        }
      });

      const QUICK_KEYS = {
        esc: '\x1b', tab: '\t', 'ctrl-c': '\x03', 'ctrl-d': '\x04', 'ctrl-l': '\x0c',
        up: '\x1b[A', down: '\x1b[B', left: '\x1b[D', right: '\x1b[C',
      };
      pane.addEventListener('click', (e) => {
        const keyBtn = e.target.closest('[data-key]');
        if (keyBtn) {
          sendData(QUICK_KEYS[keyBtn.dataset.key]);
          capEl.focus();
          return;
        }
        const sel = window.getSelection();
        if (!sel || sel.isCollapsed) capEl.focus();
      });

      const tab = {
        id,
        pane,
        tab: btn,
        focus() { capEl.focus(); syncSize(); },
        destroy() {
          ro.disconnect();
          if (ws.readyState === 1 || ws.readyState === 0) ws.close();
          pane.remove();
          btn.remove();
          tabs = tabs.filter((t) => t.id !== id);
          if (activeTab === tab) {
            activeTab = tabs[tabs.length - 1] || null;
            if (activeTab) activateTab(activeTab);
          }
        },
      };

      tabs.push(tab);
      activateTab(tab);
      return tab;
    }

    function activateTab(tab) {
      activeTab = tab;
      tabs.forEach((t) => {
        t.pane.hidden = t.id !== tab.id;
        t.tab.classList.toggle('active', t.id === tab.id);
      });
      setTimeout(() => tab.focus(), 30);
    }

    tabbar.addEventListener('click', (e) => {
      const closeBtn = e.target.closest('[data-close]');
      if (closeBtn) {
        const id = Number(closeBtn.dataset.close);
        const t = tabs.find((x) => x.id === id);
        if (t) t.destroy();
        return;
      }
      const btn = e.target.closest('.term-tab');
      if (btn) {
        const id = Number(btn.dataset.id);
        const t = tabs.find((x) => x.id === id);
        if (t) activateTab(t);
      }
    });

    $('#term-newtab', root).addEventListener('click', createTab);

    const kbHandler = (e) => {
      if (e.ctrlKey && e.shiftKey && e.key.toUpperCase() === 'T') { e.preventDefault(); createTab(); }
    };
    document.addEventListener('keydown', kbHandler);

    createTab();

    viewCleanup.push(() => {
      document.removeEventListener('keydown', kbHandler);
      tabs.slice().forEach((t) => t.destroy());
    });
  }

  // ------------------------------------------------------------------------
  // Mídias removíveis: Fitas LTO e CD/DVD (Beta)
  // ------------------------------------------------------------------------
  const MEDIA_ICO = {
    lto: '<svg viewBox="0 0 48 48" aria-hidden="true"><rect x="6" y="10" width="36" height="28" rx="4" fill="none" stroke="currentColor" stroke-width="2.4"/><circle cx="17" cy="24" r="6" fill="none" stroke="currentColor" stroke-width="2.2"/><circle cx="31" cy="24" r="6" fill="none" stroke="currentColor" stroke-width="2.2"/><circle cx="17" cy="24" r="2" fill="currentColor"/><circle cx="31" cy="24" r="2" fill="currentColor"/><path d="M17 30h14" stroke="currentColor" stroke-width="2"/></svg>',
    optical: '<svg viewBox="0 0 48 48" aria-hidden="true"><circle cx="24" cy="24" r="17" fill="none" stroke="currentColor" stroke-width="2.4"/><circle cx="24" cy="24" r="5" fill="none" stroke="currentColor" stroke-width="2.4"/><circle cx="24" cy="24" r="1.5" fill="currentColor"/><path d="M12 14l7 6M36 34l-7-6" stroke="currentColor" stroke-width="2" stroke-linecap="round"/></svg>',
  };

  function viewMedia(root) {
    if (!store.betaMedia) {
      root.innerHTML = `
        <div class="note warn">
          O suporte beta a leitores de fita LTO e CD/DVD está desativado nas configurações.
        </div>
        <div class="toolbar" style="margin-top:14px;">
          <button type="button" class="btn primary" id="md-go-settings">Ativar em Configurações</button>
        </div>`;
      $('#md-go-settings', root).addEventListener('click', () => { location.hash = '#/settings'; });
      return;
    }

    root.innerHTML = `
      <div class="media-top">
        <div class="page-head" style="margin-bottom:0;">
          <p>Suporte em beta a unidades de fita LTO (<code>/dev/nst*</code>) e gravadores/leitores de CD/DVD (<code>/dev/sr*</code>).</p>
        </div>
        <button type="button" class="btn" id="md-refresh">Atualizar unidades</button>
      </div>
      <div class="media-tools" id="md-tools"></div>
      <div id="md-tools-warn" class="note" hidden></div>
      <h2 class="section-title">Unidades de fita LTO</h2>
      <div class="media-grid" id="md-lto"><div class="skeleton"></div></div>
      <h2 class="section-title">Leitores e gravadores de CD / DVD</h2>
      <div class="media-grid" id="md-optical"><div class="skeleton"></div></div>
      <div class="toolbar" style="margin:28px 0 12px; justify-content:space-between;">
        <h2 class="section-title" style="margin:0;">Tarefas em segundo plano (fita e disco)</h2>
        <button type="button" class="fm-btn-sm" id="md-jobs-clear">Limpar concluídas</button>
      </div>
      <div class="media-jobs" id="md-jobs"></div>`;

    const toolsEl = $('#md-tools', root);
    const toolsWarnEl = $('#md-tools-warn', root);
    const ltoEl = $('#md-lto', root);
    const optEl = $('#md-optical', root);
    const jobsEl = $('#md-jobs', root);

    let inventory = { lto: [], optical: [], tools: {} };
    let jobs = [];
    let prevActiveIds = new Set();

    async function loadPlacesPaths() {
      try {
        const p = await api('/api/files/places');
        return [
          { label: 'Pasta pessoal', path: p.home || '/' },
          ...(p.pools || []).map((x) => ({ label: `Pool ${x.name} (${x.level})`, path: x.path })),
          ...(p.disks || []).map((x) => ({ label: `Disco ${x.name}`, path: x.path })),
          ...(p.mounts || []).filter((m) => m.kind === 'smb').map((m) => ({ label: `${m.name} (SMB)`, path: m.path })),
        ];
      } catch {
        return [{ label: 'Pasta pessoal', path: store.home || '/' }];
      }
    }

    function attachInlinePicker(container, { mode, startPath, extFilter = null, onApply }) {
      let curPath = startPath || store.home || '/';
      let selected = new Set();
      let entries = [];
      container.hidden = false;
      container.innerHTML = `
        <div class="panel" style="max-width:none; margin:8px 0 0; padding:14px;">
          <div class="toolbar" style="gap:8px;">
            <button type="button" class="fm-btn-sm" data-pk-up>Acima</button>
            <input type="text" data-pk-path style="flex:1;min-width:140px;background:var(--surface-2);border:1px solid var(--line);border-radius:var(--r-sm);padding:6px 10px;" value="${esc(curPath)}">
            <button type="button" class="fm-btn-sm" data-pk-go>Abrir</button>
          </div>
          <div class="picker-list" data-pk-list><div class="fm-loading" style="padding:18px;">Carregando…</div></div>
          <div class="toolbar" style="justify-content:space-between;">
            <span class="muted" data-pk-info style="font-size:13px;"></span>
            <div style="display:flex;gap:8px;">
              <button type="button" class="fm-btn-sm" data-pk-close>Fechar</button>
              <button type="button" class="fm-btn-sm primary" data-pk-use>${mode === 'dir' ? 'Usar esta pasta' : 'Confirmar seleção'}</button>
            </div>
          </div>
        </div>`;

      const pathIn = $('[data-pk-path]', container);
      const listEl = $('[data-pk-list]', container);
      const infoEl = $('[data-pk-info]', container);

      const updateInfo = () => {
        if (mode === 'dir') setText(infoEl, `Pasta atual: ${curPath}`);
        else if (mode === 'file') setText(infoEl, selected.size ? `Selecionado: ${[...selected][0]}` : 'Clique em um arquivo');
        else setText(infoEl, `${selected.size} selecionado(s)`);
      };

      const load = async (p) => {
        curPath = p;
        pathIn.value = p;
        updateInfo();
        listEl.innerHTML = '<div class="fm-loading" style="padding:18px;">Carregando…</div>';
        try {
          const res = await api(`/api/files/list?path=${encodeURIComponent(p)}`);
          if (res.error) { listEl.innerHTML = `<div class="fm-err" style="padding:18px;">${esc(res.error)}</div>`; return; }
          curPath = res.path || p;
          pathIn.value = curPath;
          entries = (res.entries || []).filter((e) => {
            if (mode === 'dir') return e.is_dir;
            if (!e.is_dir && extFilter && !e.name.toLowerCase().endsWith(extFilter)) return false;
            return true;
          });
          render();
          updateInfo();
        } catch (err) {
          listEl.innerHTML = `<div class="fm-err" style="padding:18px;">${esc(err.message)}</div>`;
        }
      };

      const render = () => {
        if (!entries.length) {
          listEl.innerHTML = '<div class="fm-empty" style="padding:18px;">Nenhum item compatível aqui.</div>';
          return;
        }
        listEl.innerHTML = entries.map((e) => {
          const isSel = selected.has(e.path);
          return `<div class="picker-row${isSel ? ' sel' : ''}" data-path="${esc(e.path)}" data-dir="${e.is_dir}">
            ${mode === 'multi' ? `<input type="checkbox" ${isSel ? 'checked' : ''} aria-label="Selecionar ${esc(e.name)}">` : ''}
            <span>${e.is_dir ? '📁' : '📄'}</span>
            <span class="picker-name">${esc(e.name)}</span>
            <span class="muted" style="font-size:12px;">${e.is_dir ? '' : fmtBytes(e.size)}</span>
          </div>`;
        }).join('');
      };

      listEl.addEventListener('click', (ev) => {
        const row = ev.target.closest('.picker-row');
        if (!row) return;
        const p = row.dataset.path;
        const isDir = row.dataset.dir === 'true';
        if (mode === 'multi' && ev.target.type === 'checkbox') {
          if (ev.target.checked) selected.add(p); else selected.delete(p);
          row.classList.toggle('sel', ev.target.checked);
          updateInfo();
          return;
        }
        if (isDir) {
          load(p);
        } else if (mode === 'file') {
          selected = new Set([p]);
          render();
          updateInfo();
        } else if (mode === 'multi') {
          if (selected.has(p)) selected.delete(p); else selected.add(p);
          render();
          updateInfo();
        }
      });

      $('[data-pk-up]', container).addEventListener('click', () => {
        const parent = curPath === '/' ? '/' : curPath.replace(/\/+$/, '').replace(/\/[^/]+$/, '') || '/';
        load(parent);
      });
      $('[data-pk-go]', container).addEventListener('click', () => load(pathIn.value.trim() || '/'));
      pathIn.addEventListener('keydown', (ev) => { if (ev.key === 'Enter') load(pathIn.value.trim() || '/'); });
      $('[data-pk-close]', container).addEventListener('click', () => { container.hidden = true; container.innerHTML = ''; });
      $('[data-pk-use]', container).addEventListener('click', () => {
        if (mode === 'dir') onApply(curPath);
        else if (mode === 'file') {
          const val = [...selected][0];
          if (!val) { toast('Selecione um arquivo.', true); return; }
          onApply(val);
        } else {
          if (!selected.size) { toast('Selecione ao menos um item.', true); return; }
          onApply([...selected]);
        }
        container.hidden = true;
        container.innerHTML = '';
      });
      load(curPath);
    }

    function renderInventory() {
      const tools = inventory.tools || {};
      const toolList = ['mt', 'tar', 'xorriso', 'growisofs', 'eject'];
      toolsEl.innerHTML = toolList.map((t) =>
        `<span class="tag ${tools[t] ? 'good' : ''}">${esc(t)}: ${tools[t] ? 'ok' : 'ausente'}</span>`
      ).join('');
      const missing = ['mt', 'xorriso', 'eject'].filter((t) => !tools[t]);
      toolsWarnEl.hidden = missing.length === 0;
      if (missing.length) {
        toolsWarnEl.innerHTML = `Ferramentas opcionais ausentes no servidor (<b>${esc(missing.join(', '))}</b>). Para suporte completo no Debian, execute: <code>sudo apt install mt-st xorriso eject</code>`;
      }

      const ltos = inventory.lto || [];
      ltoEl.innerHTML = ltos.length ? ltos.map((d) => {
        const st = d.status || {};
        const tags = [];
        if (st.online) tags.push('<span class="tag good">Fita pronta (Online)</span>');
        else if (st.no_media) tags.push('<span class="tag">Sem fita inserida</span>');
        else tags.push('<span class="tag">Aguardando status</span>');
        if (st.write_protected) tags.push('<span class="tag hot">Protegida contra gravação</span>');
        if (st.bot) tags.push('<span class="tag">Início (BOT)</span>');
        if (st.eod) tags.push('<span class="tag">Fim dos dados (EOD)</span>');
        if (st.file_number != null) tags.push(`<span class="tag">Arquivo #${st.file_number}</span>`);
        if (st.block_size != null) tags.push(`<span class="tag">Bloco ${st.block_size} B</span>`);
        return `
          <article class="media-card" data-lto="${esc(d.device)}">
            <div class="media-card-head">
              <div class="media-ico lto">${MEDIA_ICO.lto}</div>
              <div style="min-width:0;">
                <div class="media-title">${esc(d.model)}</div>
                <div class="media-sub">${esc(d.device)}${d.rev ? ` (fw ${esc(d.rev)})` : ''}</div>
              </div>
            </div>
            <div class="tags">${tags.join('')}</div>
            <div class="media-actions-row">
              <button type="button" class="btn primary" data-lto-op="list">Ler índice</button>
              <button type="button" class="btn" data-lto-op="read">Ler / Extrair</button>
              <button type="button" class="btn" data-lto-op="write">Escrever na fita</button>
            </div>
            <div class="media-actions-row">
              <button type="button" class="fm-btn-sm" data-lto-mt="status">Status</button>
              <button type="button" class="fm-btn-sm" data-lto-mt="rewind">Rebobinar</button>
              <button type="button" class="fm-btn-sm" data-lto-mt="eod">Ir ao fim (EOD)</button>
              <button type="button" class="fm-btn-sm" data-lto-mt="eject">Ejetar</button>
              <button type="button" class="fm-btn-sm danger" data-lto-mt="erase">Apagar fita</button>
            </div>
          </article>`;
      }).join('') : '<div class="note">Nenhuma unidade de fita LTO (<code>/dev/nst*</code> ou <code>/dev/st*</code>) detectada neste servidor.</div>';

      const opt = inventory.optical || [];
      optEl.innerHTML = opt.length ? opt.map((d) => {
        const m = d.media || {};
        const tags = [];
        if (m.media_present) tags.push(`<span class="tag good">${esc(m.media_type || 'Mídia inserida')}</span>`);
        else tags.push('<span class="tag">Bandeja vazia</span>');
        if (m.media_state === 'blank') tags.push('<span class="tag kind">Em branco (gravável)</span>');
        else if (m.media_state === 'appendable') tags.push('<span class="tag kind">Multisessão aberta</span>');
        else if (m.media_state === 'complete') tags.push('<span class="tag">Finalizado</span>');
        if (m.label) tags.push(`<span class="tag">Rótulo: ${esc(m.label)}</span>`);
        if (m.fstype) tags.push(`<span class="tag">${esc(m.fstype)}</span>`);
        if (d.size) tags.push(`<span class="tag">${fmtBytes(d.size)}</span>`);
        if (d.mountpoint) tags.push(`<span class="tag good">Montado em ${esc(d.mountpoint)}</span>`);
        const isRw = Boolean(m.media_type && /(RW|RE|RAM)/i.test(m.media_type));
        return `
          <article class="media-card" data-opt="${esc(d.device)}" data-label="${esc(m.label || 'disco')}">
            <div class="media-card-head">
              <div class="media-ico optical">${MEDIA_ICO.optical}</div>
              <div style="min-width:0;">
                <div class="media-title">${esc(d.model)}</div>
                <div class="media-sub">${esc(d.device)}${d.capabilities && d.capabilities.length ? ` (${esc(d.capabilities.join(', '))})` : ''}</div>
              </div>
            </div>
            <div class="tags">${tags.join('')}</div>
            <div class="media-actions-row">
              ${d.mountpoint
                ? `<button type="button" class="btn primary" data-opt-open="${esc(d.mountpoint)}">Abrir arquivos</button>
                   <button type="button" class="btn" data-opt-ctrl="umount">Desmontar</button>`
                : `<button type="button" class="btn" data-opt-ctrl="mount">Montar e ler arquivos</button>`}
              <button type="button" class="btn" data-opt-op="read_iso">Ler para .ISO</button>
              <button type="button" class="btn primary" data-opt-op="write_files">Gravar arquivos</button>
              <button type="button" class="btn" data-opt-op="write_iso">Gravar .ISO</button>
            </div>
            <div class="media-actions-row">
              <button type="button" class="fm-btn-sm" data-opt-ctrl="eject">Ejetar</button>
              <button type="button" class="fm-btn-sm" data-opt-ctrl="close_tray">Fechar bandeja</button>
              ${isRw ? `<button type="button" class="fm-btn-sm danger" data-opt-ctrl="blank_fast">Apagar mídia RW</button>` : ''}
            </div>
          </article>`;
      }).join('') : '<div class="note">Nenhum leitor ou gravador de CD/DVD (<code>/dev/sr*</code>) detectado neste servidor.</div>';
    }

    const JOB_STATE = { queued: 'Na fila', running: 'Em andamento', done: 'Concluída', error: 'Erro', cancelled: 'Cancelada' };
    function renderJobs() {
      if (!jobs.length) {
        jobsEl.innerHTML = '<div class="note">Nenhuma tarefa de fita ou disco registrada ainda.</div>';
        return;
      }
      jobsEl.innerHTML = jobs.map((j) => {
        const pct = j.status === 'done' ? 100 : (j.progress || (j.bytes_total > 0 ? Math.min(99, Math.round((j.bytes_done / j.bytes_total) * 100)) : 0));
        const active = j.status === 'queued' || j.status === 'running';
        const stateCls = j.status === 'done' ? 'online' : (j.status === 'error' || j.status === 'cancelled') ? 'faulty' : 'syncing';
        const metaParts = [];
        if (j.bytes_total) metaParts.push(`${fmtBytes(j.bytes_done)} / ${fmtBytes(j.bytes_total)}`);
        else if (j.bytes_done) metaParts.push(fmtBytes(j.bytes_done));
        if (j.files_done) metaParts.push(plural(j.files_done, 'arquivo', 'arquivos'));
        if (j.speed_bps) metaParts.push(fmtRate(j.speed_bps));
        return `
          <div class="media-job">
            <div class="fm-tf-top">
              <span class="fm-tf-name">${esc(j.label)}</span>
              <span class="state ${stateCls}">${esc(JOB_STATE[j.status] || j.status)}</span>
              ${active ? `<button type="button" class="fm-btn-sm danger" data-job-cancel="${esc(j.id)}">Cancelar</button>` : ''}
              ${j.kind === 'lto_list' && j.entries && j.entries.length ? `<button type="button" class="fm-btn-sm primary" data-job-entries="${esc(j.id)}">Ver índice (${j.entries.length})</button>` : ''}
              ${j.logs && j.logs.length ? `<button type="button" class="fm-btn-sm" data-job-log="${esc(j.id)}">Ver log</button>` : ''}
            </div>
            ${j.current_file || metaParts.length ? `<div class="fm-tf-meta"><span>${esc(j.current_file || '')}</span><span>${esc(metaParts.join(', '))}</span></div>` : ''}
            ${j.error && j.status === 'error' ? `<div class="form-error" style="min-height:0;">${esc(j.error)}</div>` : ''}
            <div class="fm-tf-bar"><i style="width:${pct}%"></i></div>
          </div>`;
      }).join('');
    }

    async function refreshDevices() {
      try {
        inventory = await api('/api/media/devices');
        renderInventory();
      } catch (e) {
        ltoEl.innerHTML = `<div class="note warn">${esc(e.message)}</div>`;
        optEl.innerHTML = '';
      }
    }

    async function refreshJobs() {
      try {
        const res = await api('/api/media/jobs');
        jobs = res.jobs || [];
        const activeIds = new Set(jobs.filter((j) => j.status === 'queued' || j.status === 'running').map((j) => j.id));
        const finishedOne = [...prevActiveIds].some((id) => !activeIds.has(id));
        prevActiveIds = activeIds;
        renderJobs();
        if (finishedOne) refreshDevices();
      } catch { /* erro já tratado ou beta desativado */ }
    }

    // ---- Modais de operação LTO ----
    async function openLtoReadModal(device, preselectedMembers = []) {
      const places = await loadPlacesPaths();
      const body = openModal({
        title: `Ler / Extrair da fita LTO (${device})`,
        subtitle: 'A extração via tar roda em segundo plano no servidor.',
        wide: true,
        html: `
          <label class="field">Pasta de destino no servidor
            <div class="input-row">
              <input type="text" id="ml-dst" value="${esc(store.home || '/')}" spellcheck="false">
              <button type="button" class="btn" id="ml-pick-dst">Procurar…</button>
            </div>
          </label>
          <div id="ml-picker" hidden></div>
          <div class="fm-dest-list">
            ${places.map((p) => `<button type="button" class="fm-dest-pick" data-dst="${esc(p.path)}"><span>${esc(p.label)}</span><span class="muted">${esc(p.path)}</span></button>`).join('')}
          </div>
          <div class="fields">
            <label class="field">Fator de bloco tar (opcional, ex.: 128 = 64 KiB)
              <input type="number" id="ml-blk" min="1" placeholder="Padrão do sistema">
            </label>
            <label class="field">Arquivos específicos (1 por linha; vazio = tudo)
              <textarea id="ml-members" rows="2" placeholder="Opcional">${esc(preselectedMembers.join('\n'))}</textarea>
            </label>
          </div>
          <label class="toggle-row"><input type="checkbox" id="ml-rewind" checked> <span>Rebobinar a fita antes de ler</span></label>
          <div class="toolbar"><button type="button" class="btn primary" id="ml-go">Iniciar extração no servidor</button></div>`,
      });
      $$('.fm-dest-pick', body).forEach((b) => b.addEventListener('click', () => { $('#ml-dst', body).value = b.dataset.dst; }));
      $('#ml-pick-dst', body).addEventListener('click', () => {
        attachInlinePicker($('#ml-picker', body), {
          mode: 'dir',
          startPath: $('#ml-dst', body).value.trim() || store.home || '/',
          onApply: (p) => { $('#ml-dst', body).value = p; },
        });
      });
      $('#ml-go', body).addEventListener('click', async () => {
        const dst_dir = $('#ml-dst', body).value.trim();
        const blk = $('#ml-blk', body).value.trim();
        const members = $('#ml-members', body).value.split(/\r?\n/).map((s) => s.trim()).filter(Boolean);
        try {
          await api('/api/media/lto/read', {
            method: 'POST',
            body: JSON.stringify({
              device,
              dst_dir,
              rewind_first: $('#ml-rewind', body).checked,
              block_factor: blk ? Number(blk) : null,
              members,
            }),
          });
          closeModal();
          toast('Extração da fita LTO iniciada no servidor.');
          refreshJobs();
        } catch (err) { toast(err.message, true); }
      });
    }

    function openLtoWriteModal(device) {
      const body = openModal({
        title: `Escrever na fita LTO (${device})`,
        subtitle: 'Grava arquivos ou pastas do servidor na fita usando tar.',
        wide: true,
        html: `
          <label class="field">Arquivos ou pastas de origem no servidor (1 caminho por linha)
            <div class="input-row">
              <textarea id="mw-src" rows="3" placeholder="/srv/backups&#10;/home/usuario/arquivo.tar.gz"></textarea>
              <button type="button" class="btn" id="mw-pick-src">Escolher…</button>
            </div>
          </label>
          <div id="mw-picker" hidden></div>
          <div class="fields">
            <label class="field">Modo de gravação na fita
              <select id="mw-mode">
                <option value="append">Anexar ao final dos dados (EOD)</option>
                <option value="overwrite">Sobrescrever do início da fita (Rebobinar)</option>
              </select>
            </label>
            <label class="field">Fator de bloco tar (opcional)
              <input type="number" id="mw-blk" min="1" placeholder="Padrão do sistema">
            </label>
          </div>
          <div class="toolbar"><button type="button" class="btn primary" id="mw-go">Iniciar gravação na fita</button></div>`,
      });
      $('#mw-pick-src', body).addEventListener('click', () => {
        attachInlinePicker($('#mw-picker', body), {
          mode: 'multi',
          startPath: store.home || '/',
          onApply: (paths) => {
            const cur = $('#mw-src', body).value.split(/\r?\n/).map((s) => s.trim()).filter(Boolean);
            $('#mw-src', body).value = [...new Set([...cur, ...paths])].join('\n');
          },
        });
      });
      $('#mw-go', body).addEventListener('click', async () => {
        const sources = $('#mw-src', body).value.split(/\r?\n/).map((s) => s.trim()).filter(Boolean);
        const mode = $('#mw-mode', body).value;
        const blk = $('#mw-blk', body).value.trim();
        if (mode === 'overwrite' && !confirm(`ATENÇÃO: sobrescrever a partir do início da fita em ${device} apagará gravações anteriores. Continuar?`)) return;
        try {
          await api('/api/media/lto/write', {
            method: 'POST',
            body: JSON.stringify({ device, sources, mode, block_factor: blk ? Number(blk) : null }),
          });
          closeModal();
          toast('Gravação na fita LTO iniciada no servidor.');
          refreshJobs();
        } catch (err) { toast(err.message, true); }
      });
    }

    // ---- Modais de operação CD / DVD ----
    async function openOpticalReadIsoModal(device, defaultLabel) {
      const places = await loadPlacesPaths();
      const body = openModal({
        title: `Extrair imagem .ISO (${device})`,
        subtitle: 'Cria uma cópia exata em arquivo .iso no servidor.',
        wide: true,
        html: `
          <div class="fields">
            <label class="field">Pasta de destino no servidor
              <div class="input-row">
                <input type="text" id="oi-dst" value="${esc(store.home || '/')}" spellcheck="false">
                <button type="button" class="btn" id="oi-pick">Procurar…</button>
              </div>
            </label>
            <label class="field">Nome do arquivo .iso
              <input type="text" id="oi-name" value="${esc((defaultLabel || 'disco') + '.iso')}">
            </label>
          </div>
          <div id="oi-picker" hidden></div>
          <div class="fm-dest-list">
            ${places.map((p) => `<button type="button" class="fm-dest-pick" data-dst="${esc(p.path)}"><span>${esc(p.label)}</span><span class="muted">${esc(p.path)}</span></button>`).join('')}
          </div>
          <div class="toolbar"><button type="button" class="btn primary" id="oi-go">Iniciar extração .ISO</button></div>`,
      });
      $$('.fm-dest-pick', body).forEach((b) => b.addEventListener('click', () => { $('#oi-dst', body).value = b.dataset.dst; }));
      $('#oi-pick', body).addEventListener('click', () => {
        attachInlinePicker($('#oi-picker', body), {
          mode: 'dir',
          startPath: $('#oi-dst', body).value.trim() || store.home || '/',
          onApply: (p) => { $('#oi-dst', body).value = p; },
        });
      });
      $('#oi-go', body).addEventListener('click', async () => {
        try {
          await api('/api/media/optical/read_iso', {
            method: 'POST',
            body: JSON.stringify({
              device,
              dst_dir: $('#oi-dst', body).value.trim(),
              filename: $('#oi-name', body).value.trim() || 'disco.iso',
            }),
          });
          closeModal();
          toast('Extração de ISO iniciada no servidor.');
          refreshJobs();
        } catch (err) { toast(err.message, true); }
      });
    }

    function openOpticalWriteFilesModal(device) {
      const body = openModal({
        title: `Gravar arquivos em CD / DVD (${device})`,
        subtitle: 'Cria sistema ISO9660/Joliet/RockRidge e grava direto na mídia.',
        wide: true,
        html: `
          <label class="field">Arquivos ou pastas para gravar (1 caminho por linha)
            <div class="input-row">
              <textarea id="of-src" rows="3" placeholder="/home/usuario/arquivos"></textarea>
              <button type="button" class="btn" id="of-pick">Escolher…</button>
            </div>
          </label>
          <div id="of-picker" hidden></div>
          <div class="fields">
            <label class="field">Rótulo do disco
              <input type="text" id="of-label" value="COBALTDECK" maxlength="32">
            </label>
            <label class="field">Velocidade (opcional)
              <input type="number" id="of-speed" min="1" max="64" placeholder="Automática">
            </label>
          </div>
          <label class="toggle-row"><input type="checkbox" id="of-multi"> <span>Manter multisessão aberta (permite gravar mais depois)</span></label>
          <label class="toggle-row"><input type="checkbox" id="of-eject" checked> <span>Ejetar disco ao concluir</span></label>
          <div class="toolbar"><button type="button" class="btn primary" id="of-go">Iniciar gravação em CD/DVD</button></div>`,
      });
      $('#of-pick', body).addEventListener('click', () => {
        attachInlinePicker($('#of-picker', body), {
          mode: 'multi',
          startPath: store.home || '/',
          onApply: (paths) => {
            const cur = $('#of-src', body).value.split(/\r?\n/).map((s) => s.trim()).filter(Boolean);
            $('#of-src', body).value = [...new Set([...cur, ...paths])].join('\n');
          },
        });
      });
      $('#of-go', body).addEventListener('click', async () => {
        const sources = $('#of-src', body).value.split(/\r?\n/).map((s) => s.trim()).filter(Boolean);
        const speed = $('#of-speed', body).value.trim();
        try {
          await api('/api/media/optical/write_files', {
            method: 'POST',
            body: JSON.stringify({
              device,
              sources,
              volume_label: $('#of-label', body).value.trim() || 'COBALTDECK',
              multisession: $('#of-multi', body).checked,
              speed: speed ? Number(speed) : null,
              eject_after: $('#of-eject', body).checked,
            }),
          });
          closeModal();
          toast('Gravação do disco iniciada no servidor.');
          refreshJobs();
        } catch (err) { toast(err.message, true); }
      });
    }

    function openOpticalWriteIsoModal(device) {
      const body = openModal({
        title: `Gravar imagem .ISO em CD / DVD (${device})`,
        subtitle: 'Grava uma imagem .iso existente no servidor diretamente no disco.',
        wide: true,
        html: `
          <label class="field">Arquivo .iso no servidor
            <div class="input-row">
              <input type="text" id="ob-iso" placeholder="/home/usuario/debian.iso" spellcheck="false">
              <button type="button" class="btn" id="ob-pick">Procurar .iso…</button>
            </div>
          </label>
          <div id="ob-picker" hidden></div>
          <label class="field" style="max-width:240px;">Velocidade (opcional)
            <input type="number" id="ob-speed" min="1" max="64" placeholder="Automática">
          </label>
          <label class="toggle-row"><input type="checkbox" id="ob-eject" checked> <span>Ejetar disco ao concluir</span></label>
          <div class="toolbar"><button type="button" class="btn primary" id="ob-go">Gravar imagem .ISO</button></div>`,
      });
      $('#ob-pick', body).addEventListener('click', () => {
        attachInlinePicker($('#ob-picker', body), {
          mode: 'file',
          extFilter: '.iso',
          startPath: store.home || '/',
          onApply: (p) => { $('#ob-iso', body).value = p; },
        });
      });
      $('#ob-go', body).addEventListener('click', async () => {
        const speed = $('#ob-speed', body).value.trim();
        try {
          await api('/api/media/optical/write_iso', {
            method: 'POST',
            body: JSON.stringify({
              device,
              iso_path: $('#ob-iso', body).value.trim(),
              speed: speed ? Number(speed) : null,
              eject_after: $('#ob-eject', body).checked,
            }),
          });
          closeModal();
          toast('Gravação da imagem ISO iniciada no servidor.');
          refreshJobs();
        } catch (err) { toast(err.message, true); }
      });
    }

    function openTapeIndexModal(job) {
      const entries = job.entries || [];
      const body = openModal({
        title: `Conteúdo da fita (${job.device})`,
        subtitle: plural(entries.length, 'entrada encontrada', 'entradas encontradas'),
        wide: true,
        html: `
          <div class="table-wrap"><table class="tbl">
            <thead><tr><th style="width:36px;"></th><th>Caminho na fita</th><th class="r">Tamanho</th><th>Modificado</th></tr></thead>
            <tbody>
              ${entries.map((e, i) => `
                <tr>
                  <td><input type="checkbox" class="tape-pick" value="${esc(e.name)}" aria-label="Selecionar ${esc(e.name)}"></td>
                  <td class="name" title="${esc(e.name)}">${esc(e.name)}</td>
                  <td class="r">${e.is_dir ? 'pasta' : fmtBytes(e.size)}</td>
                  <td>${esc(e.mtime)}</td>
                </tr>`).join('')}
            </tbody>
          </table></div>
          <div class="toolbar">
            <button type="button" class="btn primary" id="tp-extract-sel">Extrair selecionados</button>
            <button type="button" class="btn" id="tp-extract-all">Extrair tudo</button>
          </div>`,
      });
      $('#tp-extract-sel', body).addEventListener('click', () => {
        const picked = $$('.tape-pick:checked', body).map((c) => c.value);
        if (!picked.length) { toast('Marque ao menos um item.', true); return; }
        openLtoReadModal(job.device, picked);
      });
      $('#tp-extract-all', body).addEventListener('click', () => openLtoReadModal(job.device, []));
    }

    // ---- Eventos ----
    $('#md-refresh', root).addEventListener('click', refreshDevices);
    $('#md-jobs-clear', root).addEventListener('click', async () => {
      try { await api('/api/media/jobs', { method: 'DELETE' }); refreshJobs(); }
      catch (err) { toast(err.message, true); }
    });

    ltoEl.addEventListener('click', async (e) => {
      const card = e.target.closest('[data-lto]');
      if (!card) return;
      const device = card.dataset.lto;
      const opBtn = e.target.closest('[data-lto-op]');
      if (opBtn) {
        const op = opBtn.dataset.ltoOp;
        if (op === 'list') {
          try {
            await api('/api/media/lto/list', { method: 'POST', body: JSON.stringify({ device, rewind_first: true }) });
            toast(`Leitura do índice de ${device} iniciada.`);
            refreshJobs();
          } catch (err) { toast(err.message, true); }
        } else if (op === 'read') openLtoReadModal(device);
        else if (op === 'write') openLtoWriteModal(device);
        return;
      }
      const mtBtn = e.target.closest('[data-lto-mt]');
      if (mtBtn) {
        const action = mtBtn.dataset.ltoMt;
        if (action === 'erase' && !confirm(`ATENÇÃO: apagar a fita inteira em ${device} pode levar horas e destrói todos os dados. Continuar?`)) return;
        try {
          const res = await api('/api/media/lto/control', { method: 'POST', body: JSON.stringify({ device, action }) });
          if (action === 'status') { toast('Status da fita atualizado.'); refreshDevices(); }
          else if (res.job) { toast(`${res.job.label} iniciada.`); refreshJobs(); }
        } catch (err) { toast(err.message, true); }
      }
    });

    optEl.addEventListener('click', async (e) => {
      const openBtn = e.target.closest('[data-opt-open]');
      if (openBtn) {
        location.hash = `#/files?path=${encodeURIComponent(openBtn.dataset.optOpen)}`;
        return;
      }
      const card = e.target.closest('[data-opt]');
      if (!card) return;
      const device = card.dataset.opt;
      const label = card.dataset.label;
      const opBtn = e.target.closest('[data-opt-op]');
      if (opBtn) {
        const op = opBtn.dataset.optOp;
        if (op === 'read_iso') openOpticalReadIsoModal(device, label);
        else if (op === 'write_files') openOpticalWriteFilesModal(device);
        else if (op === 'write_iso') openOpticalWriteIsoModal(device);
        return;
      }
      const ctrlBtn = e.target.closest('[data-opt-ctrl]');
      if (ctrlBtn) {
        const action = ctrlBtn.dataset.optCtrl;
        if (action === 'blank_fast' && !confirm(`Apagar a mídia regravável em ${device}?`)) return;
        try {
          const res = await api('/api/media/optical/control', { method: 'POST', body: JSON.stringify({ device, action }) });
          if (res.job) { toast(`${res.job.label} iniciada.`); refreshJobs(); }
          else {
            toast(action === 'mount' ? `Disco montado em ${res.mountpoint}` : 'Comando executado.');
            refreshDevices();
          }
        } catch (err) { toast(err.message, true); }
      }
    });

    jobsEl.addEventListener('click', async (e) => {
      const cancelBtn = e.target.closest('[data-job-cancel]');
      if (cancelBtn) {
        try { await api(`/api/media/jobs/${encodeURIComponent(cancelBtn.dataset.jobCancel)}/cancel`, { method: 'POST' }); refreshJobs(); }
        catch (err) { toast(err.message, true); }
        return;
      }
      const entriesBtn = e.target.closest('[data-job-entries]');
      if (entriesBtn) {
        const job = jobs.find((x) => x.id === entriesBtn.dataset.jobEntries);
        if (job) openTapeIndexModal(job);
        return;
      }
      const logBtn = e.target.closest('[data-job-log]');
      if (logBtn) {
        const job = jobs.find((x) => x.id === logBtn.dataset.jobLog);
        if (job) {
          openModal({
            title: `Log da tarefa`,
            subtitle: job.label,
            wide: true,
            html: `<pre class="media-log">${esc((job.logs || []).join('\n') || 'Sem saída registrada.')}</pre>`,
          });
        }
      }
    });

    refreshDevices();
    refreshJobs();
    const timer = setInterval(refreshJobs, 1500);
    viewCleanup.push(() => clearInterval(timer));
  }

  // ------------------------------------------------------------------------
  // IPMI (energia, tensões, temperaturas, ventoinhas e controle PWM)
  // ------------------------------------------------------------------------
  function viewIpmi(root) {
    const fmtRpm = (v) => `${nf0.format(v)} RPM`;
    const fmtTemp = (v) => `${nf1.format(v)} °C`;
    const CAT_LABEL = { power: 'Energia', current: 'Corrente', voltage: 'Tensão', fan: 'Ventoinha', temp: 'Temperatura', other: 'Outros' };
    const ST_LABEL = { ok: 'OK', warn: 'Atenção', critical: 'Crítico', na: 'N/D', info: 'Ativo' };
    const PROFILE_LABEL = {
      auto: 'Auto-detectado',
      dell: 'Dell iDRAC',
      supermicro: 'Supermicro',
      intel: 'Intel BMC',
      asrock: 'ASRock Rack',
      hwmon: 'PWM do Kernel (hwmon)',
      unknown: 'desconhecido — selecione manualmente',
    };

    root.innerHTML = `
      <section class="strip" aria-label="Informações da controladora IPMI">
        <div><span class="k">Controladora BMC</span><strong id="ip-mfg">Carregando…</strong></div>
        <div><span class="k">Produto / Firmware</span><strong id="ip-fw">—</strong></div>
        <div><span class="k">Ventoinhas</span><strong id="ip-mode">—</strong></div>
        <div><span class="k">Saúde dos sensores</span><strong id="ip-health">—</strong></div>
      </section>
      <div id="ip-unavail" class="note warn" hidden></div>
      <div id="ip-main">
        <div class="bento">
          <article class="tile tile-ipmi-half">
            <header><h2>Consumo de energia</h2><span class="hint" id="ip-pow-hint">IPMI</span></header>
            <div class="readout"><span class="num" id="ip-pow-val">—</span><span class="unit">W</span></div>
            <div class="sub" id="ip-pow-sub">Aguardando leitura…</div>
            <div class="scope"><canvas id="ip-c-pow"></canvas></div>
          </article>

          <article class="tile tile-ipmi-half">
            <header><h2>Ventoinhas</h2><span class="hint" id="ip-fan-hint">—</span></header>
            <div class="readout"><span class="num" id="ip-fan-val">—</span><span class="unit">RPM</span></div>
            <div class="sub" id="ip-fan-sub"></div>
            <div class="scope"><canvas id="ip-c-fan"></canvas></div>
            <div class="fan-ctl" aria-label="Controle de velocidade das ventoinhas">
              <div class="fan-row">
                <button type="button" class="fan-step" id="ip-fan-dec" title="Diminuir 5%" aria-label="Diminuir velocidade em 5%">−</button>
                <input type="range" class="fan-range" id="ip-fan-range" min="10" max="100" step="1" value="50" aria-label="Velocidade alvo das ventoinhas">
                <button type="button" class="fan-step" id="ip-fan-inc" title="Aumentar 5%" aria-label="Aumentar velocidade em 5%">+</button>
                <input type="number" class="fan-num" id="ip-fan-num" min="10" max="100" value="50" aria-label="Velocidade objetiva em porcentagem">
                <span class="muted">%</span>
                <button type="button" class="btn primary" id="ip-fan-apply">Definir</button>
              </div>
              <div class="fan-presets">
                <div class="fan-presets-btns">
                  <button type="button" class="fm-btn-sm" data-fan-pct="25">25%</button>
                  <button type="button" class="fm-btn-sm" data-fan-pct="50">50%</button>
                  <button type="button" class="fm-btn-sm" data-fan-pct="75">75%</button>
                  <button type="button" class="fm-btn-sm" data-fan-pct="100">100%</button>
                  <button type="button" class="fm-btn-sm" id="ip-fan-auto">Automático</button>
                </div>
                <select class="fan-profile" id="ip-fan-profile" aria-label="Perfil de controle da BMC">
                  ${Object.entries(PROFILE_LABEL).filter(([k]) => k !== 'unknown').map(([k, v]) => `<option value="${k}">${esc(v)}</option>`).join('')}
                </select>
              </div>
              <div class="muted" id="ip-fan-note" style="font-size:12.5px;"></div>
            </div>
          </article>

          <article class="tile tile-ipmi-half">
            <header><h2>Temperaturas</h2><span class="hint" id="ip-temp-hint">Pico / Média</span></header>
            <div class="readout"><span class="num" id="ip-temp-val">—</span><span class="unit">°C</span></div>
            <div class="sub" id="ip-temp-sub"></div>
            <div class="scope"><canvas id="ip-c-temp"></canvas></div>
          </article>

          <article class="tile tile-ipmi-half">
            <header><h2>Tensões (Voltagem)</h2><span class="hint" id="ip-volt-hint">—</span></header>
            <div class="volt-grid" id="ip-volt-grid">
              <div class="muted">Lendo trilhos de tensão…</div>
            </div>
          </article>
        </div>

        <div class="toolbar" style="margin:24px 0 12px; justify-content:space-between;">
          <div class="ipmi-chips" id="ip-cats" role="group" aria-label="Filtrar sensores por categoria">
            <button type="button" class="ipmi-chip" data-cat="all" aria-pressed="true">Todos</button>
            <button type="button" class="ipmi-chip" data-cat="power" aria-pressed="false">Energia</button>
            <button type="button" class="ipmi-chip" data-cat="voltage" aria-pressed="false">Tensões</button>
            <button type="button" class="ipmi-chip" data-cat="fan" aria-pressed="false">Ventoinhas</button>
            <button type="button" class="ipmi-chip" data-cat="temp" aria-pressed="false">Temperaturas</button>
            <button type="button" class="ipmi-chip" data-cat="other" aria-pressed="false">Outros</button>
          </div>
          <input type="search" id="ip-filter" placeholder="Filtrar sensor…" aria-label="Filtrar sensores IPMI">
        </div>
        <div class="table-wrap">
          <table class="tbl">
            <thead>
              <tr><th>Sensor</th><th>Categoria</th><th class="r">Leitura</th><th class="r">Mín (LCR)</th><th class="r">Máx (UCR)</th><th>Estado</th></tr>
            </thead>
            <tbody id="ip-tbody"></tbody>
          </table>
        </div>
      </div>`;

    const cPow = new LiveChart($('#ip-c-pow', root), { series: [{ color: '--c-pow' }], fmt: fmtWatts, autoFeed: false, rowFn: (h) => [h.w || 0] });
    const cFan = new LiveChart($('#ip-c-fan', root), { series: [{ color: '--c-up' }, { color: '--c-cpu' }], fmt: fmtRpm, autoFeed: false, rowFn: (h) => [h.fan_avg || 0, (h.fans && h.fans[0]) || 0] });
    const cTemp = new LiveChart($('#ip-c-temp', root), { series: [{ color: '--c-pow' }, { color: '--c-ram' }], fmt: fmtTemp, autoFeed: false, rowFn: (h) => [h.temp_max || 0, h.temp_avg || 0] });
    viewCleanup.push(() => { cPow.destroy(); cFan.destroy(); cTemp.destroy(); });

    const rangeEl = $('#ip-fan-range', root);
    const numEl = $('#ip-fan-num', root);
    const autoBtn = $('#ip-fan-auto', root);
    const profEl = $('#ip-fan-profile', root);
    let lastData = null;
    let activeCat = 'all';
    let filterText = '';
    let fanBusy = false;

    const syncInputs = (pct) => {
      const v = Math.max(10, Math.min(100, Math.round(Number(pct) || 50)));
      if (document.activeElement !== rangeEl) rangeEl.value = String(v);
      if (document.activeElement !== numEl) numEl.value = String(v);
    };

    const renderSensorsTable = () => {
      if (!lastData) return;
      const f = filterText.toLowerCase();
      const rows = (lastData.sensors || []).filter((s) => {
        if (activeCat !== 'all') {
          if (activeCat === 'power' && s.category !== 'power' && s.category !== 'current') return false;
          if (activeCat !== 'power' && s.category !== activeCat) return false;
        }
        return !f || s.name.toLowerCase().includes(f);
      });
      $('#ip-tbody', root).innerHTML = rows.map((s) => {
        const valText = s.value != null ? `${nf1.format(s.value)}${s.unit ? ` ${esc(s.unit)}` : ''}` : esc(s.raw_value || '—');
        const stCls = s.status === 'ok' ? 'online' : s.status === 'critical' ? 'faulty' : s.status === 'warn' ? 'degraded' : 'unknown';
        return `<tr>
          <td class="name">${esc(s.name)}</td>
          <td>${esc(CAT_LABEL[s.category] || s.category)}</td>
          <td class="r"><b>${valText}</b></td>
          <td class="r">${s.lcr != null ? nf1.format(s.lcr) : '—'}</td>
          <td class="r">${s.ucr != null ? nf1.format(s.ucr) : '—'}</td>
          <td><span class="state ${stCls}">${esc(ST_LABEL[s.status] || s.raw_status || '—')}</span></td>
        </tr>`;
      }).join('') || '<tr><td colspan="6" class="muted">Nenhum sensor encontrado neste filtro.</td></tr>';
    };

    const applySnapshot = (d) => {
      lastData = d;
      const bmc = d.bmc || {};
      setText($('#ip-mfg', root), bmc.manufacturer || (d.available ? 'BMC IPMI' : 'Indisponível'));
      setText($('#ip-fw', root), [bmc.product, bmc.firmware ? `fw ${bmc.firmware}` : null].filter(Boolean).join(', ') || '—');

      const ctl = d.fan_control || {};
      const isManual = ctl.mode === 'manual';
      setText($('#ip-mode', root), isManual ? `Manual (${ctl.target_pct}%)` : 'Automático (BMC)');

      const badCount = (d.sensors || []).filter((s) => s.status === 'critical' || s.status === 'warn').length;
      setText($('#ip-health', root), !d.available ? 'Sem IPMI' : badCount ? `${plural(badCount, 'alerta', 'alertas')}` : 'Normal (OK)');

      const unavail = $('#ip-unavail', root);
      const mainEl = $('#ip-main', root);
      if (!d.available) {
        unavail.hidden = false;
        unavail.innerHTML = `<b>IPMI não disponível:</b> ${esc(d.reason || 'Verifique o dispositivo /dev/ipmi0.')}<br>
          <span class="muted">No Debian, instale e carregue os módulos com: <code>sudo apt install ipmitool &amp;&amp; sudo modprobe ipmi_devintf ipmi_si</code></span>`;
        mainEl.hidden = true;
        return;
      }
      unavail.hidden = true;
      mainEl.hidden = false;

      // Consumo em watts
      const hasIpmiPow = d.power_w != null;
      const dispPow = hasIpmiPow ? d.power_w : (d.fallback_power ? d.fallback_power.w : null);
      setText($('#ip-pow-val', root), dispPow != null ? nf1.format(dispPow) : '—');
      const dcmi = d.dcmi;
      if (dcmi && (dcmi.min_w != null || dcmi.max_w != null || dcmi.avg_w != null)) {
        $('#ip-pow-sub', root).innerHTML = `Mín <b>${dcmi.min_w != null ? fmtWatts(dcmi.min_w) : '—'}</b>, Médio <b>${dcmi.avg_w != null ? fmtWatts(dcmi.avg_w) : '—'}</b>, Máx <b>${dcmi.max_w != null ? fmtWatts(dcmi.max_w) : '—'}</b>`;
        setText($('#ip-pow-hint', root), 'DCMI');
      } else if (hasIpmiPow) {
        const pList = (d.powers || []).slice(0, 3).map((p) => `${esc(p.name)}: <b>${p.value != null ? nf1.format(p.value) : '—'} ${esc(p.unit)}</b>`).join(', ');
        $('#ip-pow-sub', root).innerHTML = pList || 'Leitura IPMI';
        setText($('#ip-pow-hint', root), 'Sensores IPMI');
      } else if (d.fallback_power) {
        $('#ip-pow-sub', root).innerHTML = `${esc(d.fallback_power.label)} (<span>BMC não expõe DCMI</span>)`;
        setText($('#ip-pow-hint', root), d.fallback_power.estimated ? 'estimado (sistema)' : 'medido (sistema)');
      } else {
        $('#ip-pow-sub', root).innerHTML = 'Sem leitura de energia disponível';
        setText($('#ip-pow-hint', root), 'IPMI');
      }

      // Ventoinhas
      const fans = d.fans || [];
      setText($('#ip-fan-val', root), d.fan_avg_rpm != null ? nf0.format(d.fan_avg_rpm) : '—');
      setText($('#ip-fan-hint', root), `${plural(fans.length, 'ventoinha', 'ventoinhas')} (${isManual ? `Manual ${ctl.target_pct}%` : 'Automático'})`);
      $('#ip-fan-sub', root).innerHTML = fans.slice(0, 4).map((f) => `${esc(f.name)}: <b>${f.value != null ? nf0.format(f.value) : '—'} RPM</b>`).join(', ') || 'Nenhuma ventoinha reportada';

      if (!fanBusy) syncInputs(ctl.target_pct || 50);
      autoBtn.classList.toggle('primary', !isManual);
      if (document.activeElement !== profEl && ctl.profile) profEl.value = ctl.profile;
      const profNote = ctl.profile === 'auto' ? `Detectado: ${PROFILE_LABEL[ctl.detected_profile] || ctl.detected_profile}` : `Perfil: ${PROFILE_LABEL[ctl.profile] || ctl.profile}`;
      setText($('#ip-fan-note', root), isManual
        ? `Controle manual ativo (${ctl.target_pct}%). ${profNote}. Clique em Automático para devolver o controle à BMC.`
        : `Controle térmico automático da BMC ativo. ${profNote}.`);

      // Temperaturas (prioriza sensores reais antes de margens negativas)
      const temps = (d.temps || []).slice().sort((a, b) => (b.value ?? -999) - (a.value ?? -999));
      setText($('#ip-temp-val', root), d.temp_max_c != null ? nf1.format(d.temp_max_c) : '—');
      $('#ip-temp-sub', root).innerHTML = temps.slice(0, 4).map((t) => `${esc(t.name)}: <b>${t.value != null ? nf1.format(t.value) : '—'} °C</b>`).join(', ') || 'Sem sensores térmicos';

      // Tensões
      const volts = d.voltages || [];
      setText($('#ip-volt-hint', root), plural(volts.length, 'trilho', 'trilhos'));
      $('#ip-volt-grid', root).innerHTML = volts.length ? volts.map((v) => {
        const cls = v.status === 'critical' ? 'bad' : v.status === 'warn' ? 'warn' : '';
        const lim = (v.lcr != null && v.ucr != null) ? `${nf1.format(v.lcr)}–${nf1.format(v.ucr)} V` : (v.status === 'ok' ? 'Normal' : ST_LABEL[v.status] || '');
        return `
          <div class="volt-item ${cls}">
            <div class="volt-top"><span class="volt-name" title="${esc(v.name)}">${esc(v.name)}</span></div>
            <div class="volt-val">${v.value != null ? `${nf1.format(v.value)} V` : esc(v.raw_value || '—')}</div>
            <div class="volt-limits">${esc(lim)}</div>
          </div>`;
      }).join('') : '<div class="muted">Nenhum sensor de tensão reportado.</div>';

      // Gráficos
      const hist = d.history || [];
      const hasPowSeries = hist.some((h) => h.w != null);
      cPow.feed(hasPowSeries ? hist : (d.fallback_power ? store.hist : hist));
      cFan.feed(hist);
      cTemp.feed(hist);
      renderSensorsTable();
    };

    const sendFan = async (mode, targetPct = null) => {
      if (fanBusy) return;
      fanBusy = true;
      try {
        const body = { mode, profile: profEl.value };
        if (targetPct != null) body.target_pct = Math.max(10, Math.min(100, Math.round(targetPct)));
        const res = await api('/api/ipmi/fan', { method: 'POST', body: JSON.stringify(body) });
        toast(mode === 'auto' ? 'Ventoinhas em modo automático (BMC).' : `Velocidade das ventoinhas definida para ${res.fan_control.target_pct}%.`);
        const snap = await api('/api/ipmi');
        applySnapshot(snap);
      } catch (err) {
        toast(err.message, true);
      } finally {
        fanBusy = false;
      }
    };

    rangeEl.addEventListener('input', () => { numEl.value = rangeEl.value; });
    numEl.addEventListener('input', () => {
      const v = Math.max(10, Math.min(100, Number(numEl.value) || 10));
      rangeEl.value = String(v);
    });
    $('#ip-fan-dec', root).addEventListener('click', () => {
      const next = Math.max(10, (Number(numEl.value) || 50) - 5);
      syncInputs(next);
      sendFan('manual', next);
    });
    $('#ip-fan-inc', root).addEventListener('click', () => {
      const next = Math.min(100, (Number(numEl.value) || 50) + 5);
      syncInputs(next);
      sendFan('manual', next);
    });
    $('#ip-fan-apply', root).addEventListener('click', () => sendFan('manual', Number(numEl.value) || 50));
    numEl.addEventListener('keydown', (e) => { if (e.key === 'Enter') sendFan('manual', Number(numEl.value) || 50); });
    $$('[data-fan-pct]', root).forEach((b) => {
      b.addEventListener('click', () => {
        const p = Number(b.dataset.fanPct);
        syncInputs(p);
        sendFan('manual', p);
      });
    });
    autoBtn.addEventListener('click', () => sendFan('auto'));
    profEl.addEventListener('change', () => {
      if (lastData && lastData.fan_control) {
        sendFan(lastData.fan_control.mode || 'auto', Number(numEl.value) || 50);
      }
    });

    $('#ip-cats', root).addEventListener('click', (e) => {
      const btn = e.target.closest('[data-cat]');
      if (!btn) return;
      activeCat = btn.dataset.cat;
      $$('[data-cat]', root).forEach((b) => b.setAttribute('aria-pressed', String(b === btn)));
      renderSensorsTable();
    });
    $('#ip-filter', root).addEventListener('input', (e) => {
      filterText = e.target.value;
      renderSensorsTable();
    });

    const stop = poll(async () => {
      const snap = await api('/api/ipmi');
      applySnapshot(snap);
    }, 2500);
    viewCleanup.push(stop);
  }

  // ------------------------------------------------------------------------
  // Energia: consumo integrado, custos e fontes (IPMI primeiro)
  // ------------------------------------------------------------------------
  class BarChart {
    constructor(canvas, opts = {}) {
      this.canvas = canvas;
      this.ctx = canvas.getContext('2d');
      this.o = { fmtTip: null, fmtX: null, fmtMax: String, highlight: -1, color: '--c-pow', ...opts };
      this.rows = [];
      this.hover = null;
      this.w = 0;
      this.h = 0;
      this.ro = new ResizeObserver(() => this.resize());
      this.ro.observe(canvas.parentElement);
      canvas.addEventListener('mousemove', (e) => {
        const n = this.rows.length;
        if (!n) return;
        const i = Math.floor((e.clientX - canvas.getBoundingClientRect().left) / (this.w / n));
        this.hover = clamp(i, 0, n - 1);
        this.draw();
      });
      canvas.addEventListener('mouseleave', () => { this.hover = null; this.draw(); });
      charts.add(this);
      this.resize();
    }

    destroy() { this.ro.disconnect(); charts.delete(this); }

    set(rows, highlight = -1) { this.rows = rows; this.o.highlight = highlight; this.draw(); }

    resize() {
      const rect = this.canvas.parentElement.getBoundingClientRect();
      const dpr = window.devicePixelRatio || 1;
      this.w = rect.width;
      this.h = rect.height;
      this.canvas.width = Math.max(1, Math.round(rect.width * dpr));
      this.canvas.height = Math.max(1, Math.round(rect.height * dpr));
      this.ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      this.draw();
    }

    draw() {
      const { ctx, o } = this;
      const W = this.w;
      const H = this.h;
      if (!W || !H) return;
      ctx.clearRect(0, 0, W, H);
      const n = this.rows.length;
      const padT = 14;
      const padB = 22;
      const plotH = H - padT - padB;
      let max = 0;
      for (const r of this.rows) max = Math.max(max, r.v || 0);
      max = niceMax(max * 1.15 || 1);

      ctx.lineWidth = 1;
      ctx.strokeStyle = cssVar('--grid');
      ctx.setLineDash([]);
      for (let i = 0; i <= 4; i += 1) {
        const y = Math.round(padT + (plotH * i) / 4) + 0.5;
        ctx.beginPath(); ctx.moveTo(0, y); ctx.lineTo(W, y); ctx.stroke();
      }

      const slot = W / Math.max(n, 1);
      const bw = Math.max(2, Math.min(slot * 0.62, 46));
      const font = `11px ${getComputedStyle(document.body).fontFamily}`;
      ctx.font = font;
      this.rows.forEach((r, i) => {
        const bh = plotH * clamp((r.v || 0) / max);
        const x = slot * i + (slot - bw) / 2;
        const y = padT + plotH - bh;
        if (bh > 0.5) {
          ctx.fillStyle = i === o.highlight ? cssVar('--accent') : cssVar(o.color);
          ctx.beginPath();
          ctx.roundRect(x, y, bw, bh, Math.min(4, bw / 2));
          ctx.fill();
        }
        const every = Math.ceil(n / 14);
        if (i % every === 0) {
          ctx.fillStyle = cssVar('--muted');
          ctx.textAlign = 'center';
          ctx.fillText(o.fmtX ? o.fmtX(r, i) : r.key, slot * i + slot / 2, H - 8);
        }
      });
      ctx.textAlign = 'left';
      ctx.fillStyle = cssVar('--muted');
      ctx.fillText(o.fmtMax(max), 6, 10);

      if (this.hover != null && this.rows[this.hover]) {
        const r = this.rows[this.hover];
        const lines = o.fmtTip ? o.fmtTip(r) : [r.key];
        ctx.font = font;
        const bw2 = Math.max(92, ...lines.map((t) => ctx.measureText(t).width)) + 16;
        const bh2 = 8 + lines.length * 16;
        const cx = slot * this.hover + slot / 2;
        const bx = clamp(cx - bw2 / 2, 4, W - bw2 - 4);
        const by = Math.max(2, padT + 2);
        ctx.fillStyle = cssVar('--surface-2');
        ctx.strokeStyle = cssVar('--line');
        ctx.beginPath(); ctx.roundRect(bx, by, bw2, bh2, 8); ctx.fill(); ctx.stroke();
        ctx.fillStyle = cssVar('--text');
        lines.forEach((t, i) => ctx.fillText(t, bx + 8, by + 16 + i * 16));
      }
    }
  }

  function viewEnergy(root) {
    const nf2 = new Intl.NumberFormat('pt-BR', { minimumFractionDigits: 2, maximumFractionDigits: 2 });
    const nf3 = new Intl.NumberFormat('pt-BR', { minimumFractionDigits: 2, maximumFractionDigits: 3 });
    let cur = 'R$';
    const fmtMoney = (v) => `${cur} ${nf2.format(v || 0)}`;
    const fmtKwh = (v) => v == null ? '—' : v >= 100 ? `${nf0.format(v)} kWh` : v >= 1 ? `${nf2.format(v)} kWh` : `${nf3.format(v)} kWh`;
    const fmtW = (v) => `${nf1.format(v)} W`;
    const fmtDate = (ts) => new Date(ts * 1000).toLocaleDateString('pt-BR', { day: '2-digit', month: '2-digit', year: 'numeric' });
    const MON = ['jan', 'fev', 'mar', 'abr', 'mai', 'jun', 'jul', 'ago', 'set', 'out', 'nov', 'dez'];

    root.innerHTML = `
      <section class="strip" aria-label="Resumo de energia">
        <div><span class="k">Fonte do consumo</span><strong id="en-src">—</strong></div>
        <div><span class="k">Preço do kWh</span><strong id="en-price">—</strong></div>
        <div><span class="k">Custo agora</span><strong id="en-rate">—</strong></div>
        <div><span class="k">Coletando desde</span><strong id="en-since">—</strong></div>
      </section>
      <div class="bento">
        <article class="tile tile-energy-live">
          <header><h2>Consumo agora</h2><span class="hint" id="en-hint"></span></header>
          <div class="readout"><span class="num" id="en-w">—</span><span class="unit">W</span></div>
          <div class="sub" id="en-sub">Aguardando leitura…</div>
          <div class="scope"><canvas id="en-c-live"></canvas></div>
        </article>
        <article class="tile tile-energy-costs">
          <header><h2>Custos</h2><span class="hint" id="en-cost-hint"></span></header>
          <ul class="cost-list">
            <li><span>Projeção 24 h (consumo atual)</span><b id="en-proj">—</b></li>
            <li><span>Hoje</span><b id="en-today">—</b><i id="en-today-k">—</i></li>
            <li><span>Este mês</span><b id="en-month">—</b><i id="en-month-k">—</i></li>
            <li><span>Desde o início</span><b id="en-total">—</b><i id="en-total-k">—</i></li>
          </ul>
        </article>
      </div>

      <section class="panel">
        <h2>Gasto por período</h2>
        <div class="toolbar" style="justify-content:space-between;">
          <div class="seg" id="en-seg" role="group" aria-label="Período do gráfico">
            <button type="button" data-g="day" data-days="30" aria-pressed="true">30 dias</button>
            <button type="button" data-g="week" data-days="90" aria-pressed="false">12 semanas</button>
            <button type="button" data-g="month" data-days="365" aria-pressed="false">12 meses</button>
            <button type="button" data-g="year" data-days="1000" aria-pressed="false">Anos</button>
          </div>
          <div class="seg" id="en-mode" role="group" aria-label="Grandeza exibida">
            <button type="button" data-m="cost" aria-pressed="true">Custo</button>
            <button type="button" data-m="kwh" aria-pressed="false">Energia</button>
          </div>
        </div>
        <div class="energy-bars"><canvas id="en-c-bars"></canvas></div>
        <div class="muted" id="en-bars-note"></div>
      </section>

      <section class="panel">
        <h2>Horário de maior gasto</h2>
        <p class="muted" id="en-prof-sub">Média por dia com dados nos últimos 30 dias.</p>
        <div class="energy-bars"><canvas id="en-c-prof"></canvas></div>
        <div class="muted" id="en-prof-note">Carregando…</div>
      </section>

      <section class="panel">
        <h2>Fontes e trilhos (IPMI)</h2>
        <p class="muted">Tensões (V) e correntes (A) das fontes reportadas pela BMC, quando disponíveis.</p>
        <div id="en-psu"><div class="muted">Lendo sensores IPMI…</div></div>
      </section>

      <section class="panel">
        <h2>Tarifa</h2>
        <p class="muted">Preço cobrado por kWh na sua conta de luz — usado para converter consumo em dinheiro.</p>
        <div class="fields">
          <label class="field">Preço do kWh<input type="number" id="en-p" min="0" step="0.01"></label>
          <label class="field">Símbolo da moeda<input type="text" id="en-c" maxlength="6" placeholder="R$, $, €…"></label>
        </div>
        <div><button type="button" class="btn primary" id="en-save">Salvar tarifa</button></div>
      </section>`;

    const canvases = $$('canvas', root);
    const live = new LiveChart(canvases[0], {
      series: [{ color: '--c-pow' }], fmt: fmtW, rowFn: (h) => [h.w || 0],
    });
    const bars = new BarChart(canvases[1], { fmtMax: (v) => fmtKwh(v) });
    const prof = new BarChart(canvases[2], { fmtMax: (v) => fmtKwh(v), highlight: -1 });
    viewCleanup.push(() => { live.destroy(); bars.destroy(); prof.destroy(); });

    let grouping = 'day';
    let days = 30;
    let mode = 'cost';
    let lastSummary = null;
    let price = 0;

    const sumList = (points, field) => points.reduce((a, p) => a + (p[field] || 0), 0);

    function applySummary(s) {
      lastSummary = s;
      cur = s.currency || 'R$';
      price = s.price || 0;
      setText($('#en-price', root), price > 0 ? `${fmtMoney(price)} / kWh` : 'configure abaixo');
      const p = s.power;
      setText($('#en-src', root), p ? p.label : 'sem sensor');
      setText($('#en-hint', root), p ? (p.estimated ? 'estimado' : 'medido') : '');
      setText($('#en-w', root), p && p.w != null ? nf1.format(p.w) : '—');
      setText($('#en-sub', root), p ? `${fmtMoney(s.cost_per_hour || 0)} por hora neste consumo` : 'Sem leitura de potência no momento.');
      setText($('#en-rate', root), s.cost_per_hour != null ? `${fmtMoney(s.cost_per_hour)}/h` : '—');
      setText($('#en-proj', root), s.cost_per_day_projected != null ? fmtMoney(s.cost_per_day_projected) : '—');
      const set = (id, d) => {
        setText($(`#${id}`, root), fmtMoney(d.cost));
        setText($(`#${id}-k`, root), fmtKwh(d.kwh));
      };
      set('en-today', s.today);
      set('en-month', s.month);
      set('en-total', s.total);
      setText($('#en-since', root), s.since ? fmtDate(s.since) : '—');
      setText($('#en-cost-hint', root), price > 0 ? `tarifa ${fmtMoney(price)}/kWh` : 'sem tarifa');
      if (document.activeElement !== $('#en-p', root)) $('#en-p', root).value = price || '';
      if (document.activeElement !== $('#en-c', root)) $('#en-c', root).value = cur;
    }

    function xLabel(r, key) {
      if (grouping === 'day') return `${key.slice(8, 10)}/${key.slice(5, 7)}`;
      if (grouping === 'week') return `S${key.slice(6)}`;
      if (grouping === 'month') return `${MON[Number(key.slice(5, 7)) - 1]}/${key.slice(2, 4)}`;
      return key;
    }

    let periodVersion = 0;
    let profileVersion = 0;
    async function loadPeriod() {
      const version = ++periodVersion;
      let data;
      try {
        data = await api(`/api/energy/history?grouping=${grouping}&days=${days}`);
      } catch (error) {
        if (version === periodVersion && root.isConnected) {
          bars.set([]);
          setText($('#en-bars-note', root), error.message);
        }
        return;
      }
      if (!root.isConnected || version !== periodVersion) return;
      const points = data.points || [];
      bars.set(points.map((p) => ({ ...p, v: mode === 'cost' ? p.cost : p.kwh })));
      const total = { kwh: sumList(points, 'kwh'), cost: sumList(points, 'cost') };
      const peakW = points.reduce((a, p) => Math.max(a, p.wmax || 0), 0);
      const primeiro = points.length ? fmtDate(points[0].t) : '—';
      const ultimo = points.length ? fmtDate(points[points.length - 1].t + 86399) : '—';
      setText($('#en-bars-note', root), points.length
        ? `Total ${primeiro.slice(0, 5)}–${ultimo.slice(0, 5)}: ${fmtKwh(total.kwh)} (${fmtMoney(total.cost)}), pico de ${fmtW(peakW)}`
        : 'Sem dados coletados ainda — o contador começa a registrar assim que o painel fica ligado.');
    }

    async function loadProfile() {
      const version = ++profileVersion;
      let data;
      try {
        data = await api(`/api/energy/profile?days=${Math.min(days, 365)}`);
      } catch (error) {
        if (version === profileVersion && root.isConnected) {
          prof.set([], -1);
          setText($('#en-prof-note', root), error.message);
        }
        return;
      }
      if (!root.isConnected || version !== profileVersion) return;
      const peak = data.peak;
      prof.set((data.rows || []).map((r) => ({ ...r, v: mode === 'cost' ? r.cost_avg : r.kwh_avg })), peak ? peak.hour : -1);
      setText($('#en-prof-sub', root), `Média por dia com dados nos últimos ${data.days_window} dias (${data.days} dia(s) com coleta).`);
      setText($('#en-prof-note', root), peak
        ? `Pico: ${peak.hour}h — ${fmtKwh(peak.kwh_avg)} (~${fmtMoney(peak.cost_avg)}) por dia, em média.`
        : 'Sem dados coletados ainda.');
    }

    function applyMode() {
      $$('#en-mode button', root).forEach((b) => b.setAttribute('aria-pressed', String(b.dataset.m === mode)));
      loadPeriod();
      loadProfile();
    }

    $('#en-seg', root).addEventListener('click', (e) => {
      const b = e.target.closest('[data-g]');
      if (!b) return;
      grouping = b.dataset.g;
      days = Number(b.dataset.days);
      $$('#en-seg button', root).forEach((x) => x.setAttribute('aria-pressed', String(x === b)));
      loadPeriod();
      loadProfile();
    });
    $('#en-mode', root).addEventListener('click', (e) => {
      const b = e.target.closest('[data-m]');
      if (!b) return;
      mode = b.dataset.m;
      applyMode();
    });

    bars.o.fmtTip = (r) => [
      grouping === 'day' ? fmtDate(r.t) : xLabel(r, r.key),
      `${fmtMoney(r.cost)} (${fmtKwh(r.kwh)})`,
      r.wmax ? `pico ${fmtW(r.wmax)}` : '',
    ].filter(Boolean);
    prof.o.fmtTip = (r) => [
      `${r.hour}h`,
      `${fmtKwh(r.kwh_avg)} / dia (~${fmtMoney(r.cost_avg)})`,
      `total no período: ${fmtKwh(r.kwh_total)}`,
    ];
    bars.o.fmtX = (r) => xLabel(r, r.key);
    prof.o.fmtX = (r) => `${r.hour}h`;

    // Fontes via IPMI: tensões e correntes por PSU.
    const ST = { ok: 'OK', warn: 'Atenção', critical: 'Crítico', na: 'N/D', info: 'Ativo' };
    const fmtArr = (v, unit) => {
      if (v == null) return '—';
      const list = Array.isArray(v) ? v : [v];
      return `${list.map((x) => nf1.format(x)).join(' / ')} ${unit}`;
    };
    function renderPsu(snap) {
      const el = $('#en-psu', root);
      if (!snap) return;
      if (!snap.available) {
        el.innerHTML = `<div class="note">${esc(snap.reason || 'IPMI não disponível neste servidor.')}</div>`;
        return;
      }
      const psus = snap.psu || [];
      if (!psus.length) {
        el.innerHTML = `<div class="note">A BMC não expõe sensores identificados por fonte (PS1, PS2…). `
          + `Sensores de tensão/corrente genéricos aparecem na aba <b>IPMI</b>.</div>`;
        return;
      }
      el.innerHTML = `<div class="psu-grid">${psus.map((p) => `
        <article class="tile tile-psu">
          <header><h2>${esc(p.id)}</h2><span class="hint">${esc(ST[p.status] || p.status)}</span></header>
          <div class="psu-rows">
            <div><span class="k">Tensão</span><strong>${esc(fmtArr(p.voltage_v, 'V'))}</strong></div>
            <div><span class="k">Corrente</span><strong>${esc(fmtArr(p.current_a, 'A'))}</strong></div>
            <div><span class="k">Potência</span><strong>${esc(fmtArr(p.power_w, 'W'))}</strong></div>
          </div>
        </article>`).join('')}</div>`;
    }

    viewCleanup.push(poll(async () => {
      applySummary(await api('/api/energy/summary'));
    }, 5000));
    viewCleanup.push(poll(() => loadPeriod(), 60000));
    viewCleanup.push(poll(() => loadProfile(), 60000));
    viewCleanup.push(poll(async () => {
      renderPsu(await api('/api/ipmi'));
    }, 5000));

    $('#en-save', root).addEventListener('click', async () => {
      const rawP = $('#en-p', root).value.trim();
      const body = {
        energy_currency: $('#en-c', root).value.trim() || 'R$',
      };
      if (rawP !== '') body.energy_price_per_kwh = Number(rawP);
      try {
        const res = await api('/api/settings', { method: 'POST', body: JSON.stringify(body) });
        applySummary({ ...lastSummary, price: res.settings.energy_price_per_kwh, currency: res.settings.energy_currency });
        toast('Tarifa salva. Os gráficos de custo já consideram o novo preço.');
        loadPeriod();
        loadProfile();
      } catch (ex) {
        toast(ex.message, true);
      }
    });
  }

  // ------------------------------------------------------------------------
  // Rotas
  // ------------------------------------------------------------------------
  function viewInfrastructure(root, params) {
    if (window.CDInfra?.render) {
      window.CDInfra.render(root, params);
    } else {
      root.innerHTML = '<div class="note warn">Módulo de infraestrutura não carregado.</div>';
    }
  }

  const ROUTES = {
    overview: { title: 'Visão geral', render: viewOverview },
    infrastructure: { title: 'Servidores', render: viewInfrastructure },
    disks: { title: 'Discos', render: viewDisks },
    files: { title: 'Arquivos', render: viewFiles },
    media: { title: 'Fitas LTO e CD/DVD', render: viewMedia },
    ipmi: { title: 'IPMI', render: viewIpmi },
    energy: { title: 'Energia', render: viewEnergy },
    terminal: { title: 'Terminal', render: viewTerminal },
    settings: { title: 'Configurações', render: viewSettings },
  };

  function route() {
    if (!store.active) return;
    const raw = location.hash.replace(/^#\//, '') || 'overview';
    const [id, query = ''] = raw.split('?');
    const params = new URLSearchParams(query);
    const r = ROUTES[id] || ROUTES.overview;
    const key = ROUTES[id] ? id : 'overview';
    closeModal();
    viewCleanup.forEach((fn) => fn());
    viewCleanup = [];
    hooks.sample = [];
    hooks.hello = [];
    const view = $('#view');
    const screen = document.createElement('div');
    view.replaceChildren(screen);
    r.render(screen, params);
    $$('[data-route]').forEach((a) => {
      if (a.dataset.route === key) a.setAttribute('aria-current', 'page'); else a.removeAttribute('aria-current');
    });
    setText($('#page-title'), r.title);
    document.title = `${r.title} - ${store.sys ? store.sys.hostname : 'Painel'}`;
  }
  window.addEventListener('hashchange', route);

  // ------------------------------------------------------------------------
  // Conexão em tempo real
  // ------------------------------------------------------------------------
  let socket = null;
  let socketTimer = null;
  let socketDelay = 1000;

  function setLive(state) {
    const el = $('#live');
    if (!el) return;
    el.className = state === 'bad' ? 'live bad' : 'live';
    el.hidden = state === 'ok';
    setText(el, state === 'bad' ? 'Desconectado' : 'Conectando');
  }

  function onSample(m) {
    store.last = m;
    store.hist.push({ t: m.ts, cpu: m.cpu, ram: m.ram.pct, up: m.net.up, down: m.net.down, w: m.power.w });
    if (store.hist.length > 300) store.hist.shift();
    refreshCharts();
    hooks.sample.slice().forEach((fn) => fn(m));
  }

  function connectSocket() {
    clearTimeout(socketTimer);
    const proto = location.protocol === 'https:' ? 'wss' : 'ws';
    socket = new WebSocket(`${proto}://${location.host}/ws/metrics`);
    socket.onopen = () => { socketDelay = 1000; };
    socket.onmessage = (ev) => {
      const m = JSON.parse(ev.data);
      if (m.type === 'hello') {
        store.sys = m.system;
        store.hist = m.history.map((h) => ({ ...h }));
        setLive('ok');
        refreshCharts();
        hooks.hello.slice().forEach((fn) => fn());
      } else if (m.type === 'sample') {
        onSample(m);
      }
    };
    socket.onclose = (ev) => {
      setLive('bad');
      if (!store.active) return;
      if (ev.code === 4401) { showLogin(); return; }
      socketTimer = setTimeout(connectSocket, socketDelay);
      socketDelay = Math.min(socketDelay * 2, 15000);
    };
  }

  // ------------------------------------------------------------------------
  // Login e inicialização
  // ------------------------------------------------------------------------
  function showLogin() {
    sessionGeneration += 1;
    store.active = false;
    clearTimeout(socketTimer);
    if (socket) { socket.onclose = null; socket.close(); socket = null; }
    closeModal();
    viewCleanup.forEach((fn) => fn());
    viewCleanup = [];
    hooks.sample = [];
    hooks.hello = [];
    $('#view').replaceChildren();
    applyAccent(null);
    setBetaMedia(false);
    setInfrastructure(false);
    $('#app').hidden = true;
    $('#login').hidden = false;
    $('#login-form [name=username]').focus();
  }

  async function startApp() {
    const generation = sessionGeneration;
    store.sys = await api('/api/system');
    try { applyAccent((await api('/api/preferences')).accent); } catch { applyAccent(null); }
    try { setBetaMedia((await api('/api/settings')).settings?.beta_media_drives); } catch { setBetaMedia(false); }
    try {
      const infra = await api('/api/v1/infrastructure/config');
      setInfrastructure(Boolean(infra.config?.enabled));
    } catch { setInfrastructure(false); } // backend Python: recurso indisponível
    if (generation !== sessionGeneration) return;
    store.active = true;
    store.last = null;
    $('#login').hidden = true;
    $('#app').hidden = false;
    setText($('#brand-host'), store.sys.hostname);
    setText($('#who'), store.user);
    if (!location.hash) history.replaceState(null, '', '#/overview');
    setLive('connecting');
    connectSocket();
    route();
  }

  $('#login-form').addEventListener('submit', async (e) => {
    e.preventDefault();
    const form = e.currentTarget;
    const err = $('#login-error');
    err.textContent = '';
    const btn = $('button', form);
    btn.disabled = true;
    const credentials = { username: form.username.value, password: form.password.value };
    form.password.value = '';
    try {
      const res = await api('/api/login', {
        method: 'POST',
        body: JSON.stringify(credentials),
      });
      store.user = res.user;
      try { store.home = (await api('/api/me')).home || '/'; } catch { store.home = '/'; }
      await startApp();
    } catch (ex) {
      err.textContent = ex.message;
    } finally {
      btn.disabled = false;
    }
  });

  $('#logout').addEventListener('click', async () => {
    try { await api('/api/logout', { method: 'POST' }); } catch { /* já saiu */ }
    showLogin();
  });

  $$('[data-theme-btn]').forEach((b) => b.addEventListener('click', () => setTheme(b.dataset.themeBtn)));
  setTheme(currentTheme());
  initAccentQuick();

  // Ponte mínima para módulos opcionais, sem expor o roteador ou os serviços
  // internos. infrastructure.js só usa estas funções depois do login.
  window.CD = {
    api,
    esc,
    toast,
    fmtBytes,
    fmtUptime,
    nf0,
    nf1,
    openModal,
    closeModal,
    setInfrastructure,
  };

  (async () => {
    try {
      const me = await api('/api/me');
      store.user = me.user;
      store.home = me.home || '/';
      await startApp();
    } catch {
      showLogin();
    }
  })();
})();
