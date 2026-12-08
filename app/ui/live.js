// The live panel (live.html): what Capture live reads, in a small window BABEL keeps above the game. It only shows what
// it is sent: the app reads the character every 2 s while the capture runs and posts { live } here (live.rs):
//   name, at (Unix s), vitals { level, hp, maxHp, mp, maxMp, digitalized }, error (when the game couldn't be read),
//   effects [{ id, name, stack, ends, icon, iconUrl, lines: [{ text, cond, note }], tip }] (dash\live.json), rough,
//   sheet: the Overview's "Key stats and affinities" as the main page works them out (app.js liveSheet):
//     { groups: [{ title, rows: [{ key, label, unit, cap, total, totalDigi, live: [{ value, ends, digi, source }] }] }],
//       aff: { normal: [{ name, boost, cap, res }], digi: [...] }, demon }.
// A total loses an effect's share once its time is up (as the main page does); the times left count down here.
(() => {
  'use strict';
  const wv = window.chrome && window.chrome.webview;
  const $ = (id) => document.getElementById(id);
  function h(tag, attrs, ...kids) {
    const el = document.createElement(tag);
    if (attrs) for (const [k, v] of Object.entries(attrs)) {
      if (v === null || v === undefined || v === false) continue;
      if (k === 'class') el.className = v;
      else if (k === 'text') el.textContent = v;
      else if (k === 'style') el.setAttribute('style', v);
      else if (k.startsWith('on')) el.addEventListener(k.slice(2), v);
      else el.setAttribute(k, String(v));
    }
    for (const kid of kids.flat(3)) if (kid !== null && kid !== undefined && kid !== false) el.append(kid);
    return el;
  }
  const send = (cmd) => { if (wv) wv.postMessage({ cmd }); };
  const n0 = (v) => (Number.isFinite(Number(v)) ? Number(v) : 0);
  const nf = new Intl.NumberFormat(undefined, { maximumFractionDigits: 2 });
  /** "+60%", "−75%", "5,650" (a plain number for a stat without a unit; a percent always signed) */
  const fmt = (v, unit, signed) => {
    const n = Math.round(n0(v) * 100) / 100;
    const sign = n < 0 ? '−' : n > 0 && (unit === '%' || signed) ? '+' : '';
    return sign + nf.format(Math.abs(n)) + (unit || '');
  };
  const now = () => Date.now() / 1000;
  const ended = (x) => x.ends !== null && x.ends !== undefined && x.ends <= now();
  /** "12:05" under an hour, "3 h 5 min", "2 days"; "—" with no timer */
  function left(ends) {
    if (ends === null || ends === undefined) return '—';
    const s = Math.max(0, Math.floor(ends - now()));
    if (s < 3600) return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, '0')}`;
    if (s < 86400) return `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min`;
    const d = Math.floor(s / 86400);
    return `${d} day${d === 1 ? '' : 's'}`;
  }

  // The panel's own short names (the user's, 2026-12-08), and the lines that sit alone in their row so the pairs line up
  // side by side (LB Chance | LB Power, LB Cap alone, TA Chance | TA Power, Pursuit Chance | Pursuit Power).
  const SHORT = { lb_chance: 'LB Chance', lb_power: 'LB Power', lb_cap: 'LB Cap', ta_chance: 'TA Chance', ta_power: 'TA Power',
    pursuit_chance: 'Pursuit Chance', pursuit_power: 'Pursuit Power' };
  const SOLO = new Set(['lb_cap']);

  let L = null;   // the last { live } sent
  let drawnAt = 0;   // when it was last drawn (Unix s)

  // A value that changed between two readings lights its whole row up, which fades out over FLASH seconds (the user's
  // wish, 2026-12-08). Compared with what the row showed before, whatever the mode: digitalizing lights up every value
  // it moved (the user, the same day). Kept across redraws: a redraw picks the fade up where it was (a negative
  // animation delay). HP/MP are left out: they change all the time in a fight.
  // Its colour says which way (the user's wish, 2026-12-08): green when the change is good for you, red when it is bad,
  // purple when it went both ways (an affinity row whose boost rose and resist fell). For damage taken, cooldown,
  // incantation and skill costs, lower is better (the Overview's lowIsGood), so there a drop is green.
  const FLASH = 8;
  const LOW_IS_GOOD = /^taken_|^cooldown$|^incantation$|_cost$/;
  const seen = new Map(), flashAt = new Map();   // key -> { text, nums }, key -> { at, cls }
  /** The row's highlight: null, or { cls, style } (its colour class, and the style that continues its fade). `text` is
   *  what the row shows, `nums` the numbers it compares (higher is better unless `lowGood`). */
  function flash(key, text, nums, lowGood) {
    const before = seen.get(key);
    seen.set(key, { text, nums });
    if (before !== undefined && before.text !== text) {
      let up = false, down = false;
      nums.forEach((n, i) => { const b = n0(before.nums[i]); if (n0(n) > b) up = true; if (n0(n) < b) down = true; });
      const good = up === down ? null : (up !== !!lowGood);
      flashAt.set(key, { at: now(), cls: good === null ? 'flash' : good ? 'flash flash-good' : 'flash flash-bad' });
    }
    const f = flashAt.get(key);
    if (f === undefined) return null;
    const age = now() - f.at;
    if (age >= FLASH) { flashAt.delete(key); return null; }
    return { cls: f.cls, style: `--fd:-${age.toFixed(2)}s` };
  }

  // ---- the sections: the player hides some and puts them in their own order (Sections in the header) ----
  // Kept in the profile's storage (shared with the main window): babel-live-order (ids), babel-live-hidden (ids).
  // The stat groups are the Overview's (SHEET in app.js); a group the Overview adds later goes in after the known ones.
  const SECTIONS = [['vitals', 'HP and MP'], ['g:Offence', 'Offence'], ['g:Experience', 'Experience'], ['g:Skill costs', 'Skill costs'],
    ['g:Damage dealt', 'Damage dealt'], ['g:Damage taken', 'Damage taken'], ['g:Action boosts', 'Action boosts'], ['g:Speed', 'Speed'],
    ['aff', 'Affinity'], ['effects', 'Effects on you']];
  const load = (k, d) => { try { return JSON.parse(localStorage.getItem(k) || '') ?? d; } catch (e) { return d; } };
  const save = (k, v) => { try { localStorage.setItem(k, JSON.stringify(v)); } catch (e) { /* preferences only */ } };
  /** Every section as [id, name], the known ones and any stat group the sheet has besides them. */
  function allSections() {
    const out = SECTIONS.slice();
    ((L && L.sheet && L.sheet.groups) || []).forEach((g) => { if (!out.some(([id]) => id === 'g:' + g.title)) out.splice(out.findIndex(([id]) => id === 'aff'), 0, ['g:' + g.title, g.title]); });
    return out;
  }
  /** The ids in the player's order: the saved ones first, then any not in it yet (where they are by default). */
  function sectionOrder() {
    const all = allSections().map(([id]) => id), saved = load('babel-live-order', []).filter((id) => all.includes(id));
    const out = saved.slice();
    all.forEach((id, i) => { if (!out.includes(id)) { const after = all.slice(0, i).reverse().find((x) => out.includes(x)); out.splice(after ? out.indexOf(after) + 1 : 0, 0, id); } });
    return out;
  }
  const hiddenSections = () => new Set(load('babel-live-hidden', []));

  const EYE = { eye: '<path d="M2.5 12S6 5.5 12 5.5 21.5 12 21.5 12 18 18.5 12 18.5 2.5 12 2.5 12z"/><circle cx="12" cy="12" r="3"/>',
    'eye-off': '<path d="M2.5 12S6 5.5 12 5.5 21.5 12 21.5 12 18 18.5 12 18.5 2.5 12 2.5 12z"/><circle cx="12" cy="12" r="3"/><path d="M4 4l16 16"/>',
    grip: '<circle cx="9" cy="6" r="1.2"/><circle cx="15" cy="6" r="1.2"/><circle cx="9" cy="12" r="1.2"/><circle cx="15" cy="12" r="1.2"/><circle cx="9" cy="18" r="1.2"/><circle cx="15" cy="18" r="1.2"/>' };
  function icon(name) {
    const s = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
    s.setAttribute('class', 'icon'); s.setAttribute('viewBox', '0 0 24 24'); s.setAttribute('aria-hidden', 'true');
    s.innerHTML = EYE[name] || '';
    return s;
  }

  /** The Sections editor (under the header): each section with an eye (show / hide) and a handle to drag it up or down
   *  (or the arrow keys on the handle). Every change is saved and drawn at once. */
  function drawEditor() {
    const box = $('edit');
    if (box.hidden) return;
    const hid = hiddenSections(), names = new Map(allSections());
    const list = h('ul', { class: 'x-list' });
    const keep = () => { save('babel-live-order', [...list.children].map((li) => li.dataset.id)); draw(); };
    sectionOrder().forEach((id) => {
      const off = hid.has(id);
      const grip = h('button', { class: 'x-grip', type: 'button', title: 'Drag to move (or the arrow keys)', 'aria-label': `Move ${names.get(id)}` }, icon('grip'));
      const li = h('li', { class: off ? 'off' : null, 'data-id': id }, grip, h('span', { class: 'x-name', text: names.get(id) }),
        h('button', { class: 'p-btn x-eye', type: 'button', title: off ? 'Show this section' : 'Hide this section', 'aria-label': `${off ? 'Show' : 'Hide'} ${names.get(id)}`, 'aria-pressed': String(!off),
          onclick: () => { const ids = [...hiddenSections()].filter((x) => x !== id); if (!off) ids.push(id); save('babel-live-hidden', ids); drawEditor(); draw(); } }, icon(off ? 'eye-off' : 'eye')));
      // drag by the handle: the row follows the pointer among the others. Listened for on the window: moving the row in
      // the list takes it out of the page for a moment, which ends any pointer capture on it.
      grip.addEventListener('pointerdown', (e) => {
        if (e.button !== 0) return;
        e.preventDefault();
        li.classList.add('dragging');
        const move = (ev) => {
          const others = [...list.children].filter((x) => x !== li);
          const before = others.find((x) => { const r = x.getBoundingClientRect(); return ev.clientY < r.top + r.height / 2; }) || null;
          if (li.nextElementSibling !== before) list.insertBefore(li, before);
        };
        const up = () => {
          window.removeEventListener('pointermove', move);
          window.removeEventListener('pointerup', up);
          window.removeEventListener('pointercancel', up);
          li.classList.remove('dragging');
          keep();
        };
        window.addEventListener('pointermove', move);
        window.addEventListener('pointerup', up);
        window.addEventListener('pointercancel', up);
      });
      grip.addEventListener('keydown', (e) => {
        if (e.key !== 'ArrowUp' && e.key !== 'ArrowDown') return;
        e.preventDefault();
        const to = e.key === 'ArrowUp' ? li.previousElementSibling : li.nextElementSibling?.nextElementSibling ?? null;
        if (e.key === 'ArrowUp' && !to) return;
        list.insertBefore(li, to);
        grip.focus();
        keep();
      });
      list.append(li);
    });
    box.replaceChildren(h('div', { class: 'x-head' }, h('b', { text: 'Sections' }),
      h('button', { class: 'p-btn x-reset', type: 'button', title: 'Show every section, in the Overview’s order', onclick: () => { save('babel-live-order', []); save('babel-live-hidden', []); drawEditor(); draw(); } }, 'Reset'),
      h('button', { class: 'btn p-stop', type: 'button', onclick: () => toggleEditor(false) }, 'Done')), list);
  }
  function toggleEditor(open) {
    const box = $('edit');
    const wasOpen = !box.hidden;
    box.hidden = !(open ?? box.hidden);
    $('sections').setAttribute('aria-expanded', String(!box.hidden));
    drawEditor();
    if (wasOpen && box.hidden) fitWindow();   // sections shown or hidden: the window takes its new height
  }

  // The window's height: enough for everything it shows (the header, the body's whole content), which the app turns into
  // the window's size, centred on the right edge of the screen (main.rs Panel::fit; at most the screen's height, then
  // it scrolls). Asked once the first full drawing is in, and again when the sections change.
  let fitted = false;
  function fitWindow() {
    if (!wv) return;
    requestAnimationFrame(() => {
      const body = $('body');
      const height = document.body.scrollHeight - body.clientHeight + body.scrollHeight;
      wv.postMessage({ cmd: 'fit', height: Math.ceil(height) });
    });
  }

  // ---- the effect icons' tooltip: name, time left (counting down while it shows), what it gives, the game's text ----
  let tipFor = null;   // [icon element, effect] while the tooltip shows
  function fillTip() {
    if (!tipFor) return;
    const [el, e] = tipFor, tip = $('tip');
    const what = (e.lines || []).filter((l) => l.cond !== 'unparsed' && l.cond !== 'inactive')
      .map((l) => l.text + (l.cond === 'digitalized' ? ' (digitalized)' : l.cond === 'situational' ? ` (${l.note || 'some fights'})` : ''));
    tip.replaceChildren(h('b', { text: e.name + (e.stack > 1 ? ` ×${e.stack}` : '') }),
      h('span', { class: 't-left', text: e.ends === null || e.ends === undefined ? 'No timer' : `${left(e.ends)} left` }),
      what.length ? h('span', { class: 't-what', text: what.join('\n') }) : h('span', { class: 't-none', text: 'Nothing the totals can count' }),
      e.tip ? h('span', { class: 't-desc', text: e.tip }) : null);
    // under the icon, kept inside the window
    tip.hidden = false;
    const r = el.getBoundingClientRect(), w = tip.offsetWidth, hgt = tip.offsetHeight;
    const x = Math.max(4, Math.min(window.innerWidth - w - 4, r.left + r.width / 2 - w / 2));
    const y = r.bottom + 6 + hgt > window.innerHeight - 4 ? r.top - 6 - hgt : r.bottom + 6;
    tip.style.left = `${x}px`; tip.style.top = `${Math.max(4, y)}px`;
  }
  function showTip(el, e) { tipFor = [el, e]; fillTip(); }
  function hideTip(el) { if (tipFor && tipFor[0] === el) { tipFor = null; $('tip').hidden = true; } }

  function draw() {
    const body = $('body');
    tipFor = null; $('tip').hidden = true;   // its icon is drawn again
    if (!L || L.starting) { body.replaceChildren(h('p', { class: 'p-note', text: 'Reading the game…' })); return; }
    const out = [];
    const sec = new Map();   // section id -> its element (see SECTIONS)
    if (L.error) out.push(h('p', { class: 'p-err', text: `${L.error} Trying again every few seconds.` }));
    const v = L.vitals, digi = !!(v && v.digitalized);
    if (v) {
      const bar = (cls, name, cur, max) => h('div', { class: 'v-row ' + cls }, h('span', { text: name }),
        h('span', { class: 'v-bar' }, h('i', { style: `width:${max > 0 ? Math.max(0, Math.min(100, (cur / max) * 100)) : 0}%` })),
        h('span', { text: `${nf.format(cur)} / ${nf.format(max)}` }));
      sec.set('vitals', h('div', { class: 'v-bars' }, bar('v-hp', 'HP', v.hp, v.maxHp), bar('v-mp', 'MP', v.mp, v.maxMp)));
    }
    // the Overview's "Key stats and affinities", in the mode the game is in (digitalized or not), grouped as there
    const sheet = L.sheet;
    if (!sheet) out.push(h('p', { class: 'p-note', text: 'The key stats come from BABEL’s Overview: they show here once it has loaded.' }));
    else {
      sec.set('mode', h('div', { class: 's-mode', text: digi ? `Key stats, digitalized${sheet.demon ? ` with ${sheet.demon}` : ''}` : 'Key stats, not digitalized' }));
      sheet.groups.forEach((g) => {
        const rows = g.rows.map((s) => {
          // an effect that has ended since the numbers were made leaves the total
          const mine = (s.live || []).filter((p) => digi || !p.digi);
          const on = mine.filter((p) => !ended(p)), gone = mine.filter(ended).reduce((a, p) => a + n0(p.value), 0);
          const total = n0(digi ? s.totalDigi : s.total) - gone, fx = on.reduce((a, p) => a + n0(p.value), 0);
          const over = s.cap !== null && s.cap !== undefined && (s.cap < 0 ? total <= s.cap : total >= s.cap);
          const tip = [`${s.label} ${fmt(total, s.unit, true)}`, s.cap !== null && s.cap !== undefined ? `cap ${fmt(s.cap, s.unit, true)}${over ? ' (reached)' : ''}` : null,
            fx ? `of which the effects on you ${fmt(fx, s.unit, true)}: ${on.map((p) => `${p.source} ${fmt(p.value, s.unit, true)}`).join(', ')}` : null].filter(Boolean).join(' · ');
          const lit = flash(s.key, `${fmt(total, s.unit, true)}|${fmt(fx, s.unit, true)}`, [total], LOW_IS_GOOD.test(s.key));
          return h('div', { class: 's-row' + (fx ? ' boosted' : '') + (total ? '' : ' zero') + (over ? ' capped' : '') + (lit ? ' ' + lit.cls : '') + (SOLO.has(s.key) ? ' s-solo' : ''), style: lit && lit.style, title: tip },
            h('span', { class: 's-name', text: SHORT[s.key] || s.label }),
            fx ? h('span', { class: 's-fx', text: fmt(fx, s.unit, true) }) : null,
            h('span', { class: 's-val', text: fmt(total, s.unit, true) }));
        });
        if (rows.length) sec.set('g:' + g.title, h('div', null, h('div', { class: 's-head', text: g.title }), h('div', { class: 's-grid' }, rows)));
      });
      // affinity: each element with a boost, a raised cap or a resistance, as the Overview's table has them
      const aff = (digi ? sheet.aff.digi : sheet.aff.normal) || [];
      sec.set('aff', h('div', null, h('div', { class: 's-head', text: 'Affinity' }),
        aff.length ? h('table', { class: 'a-tbl' },
          h('thead', null, h('tr', null, h('th', { text: 'Element' }), h('th', { text: 'Boost' }), h('th', { text: 'Cap' }), h('th', { text: 'Resist' }))),
          h('tbody', null, aff.map((a) => [a, flash(`aff:${a.name}`, `${a.boost}|${a.cap}|${a.res}`, [a.boost, a.cap, a.res], false)]).map(([a, lit]) => h('tr', { class: lit ? lit.cls : null, style: lit && lit.style }, h('td', { text: a.name }),
            h('td', { class: a.boost ? '' : 'zero', text: a.boost ? fmt(a.boost, '%', true) : '–' }),
            h('td', { class: a.cap > 100 ? 'raised' : 'zero', text: `${nf.format(a.cap)}%` }),
            h('td', { class: a.res < 0 ? 'bad' : a.res ? '' : 'zero', text: a.res ? fmt(a.res, '%', true) : '–' })))))
          : h('p', { class: 'p-note', text: 'No affinity bonuses.' })));
    }
    // the effects on you, the soonest to end first
    const effects = (L.effects || []).filter((e) => !ended(e)).sort((a, b) => (a.ends ?? Infinity) - (b.ends ?? Infinity));
    const shown = (l) => l.cond !== 'unparsed' && l.cond !== 'inactive';
    sec.set('effects', h('div', null, h('div', { class: 's-head', text: effects.length ? `Effects on you (${effects.length})` : 'Effects on you' }),
      effects.length ? h('ul', { class: 'e-list' }, effects.map((e) => {
        const what = (e.lines || []).filter(shown).map((l) => l.text + (l.cond === 'digitalized' ? ' (digi)' : l.cond === 'situational' ? ` (${l.note || 'some fights'})` : '')).join(' · ');
        const s = e.ends === null || e.ends === undefined ? Infinity : e.ends - now();
        return h('li', { title: [e.name, e.tip].filter(Boolean).join('\n') },
          e.iconUrl ? h('img', { class: 'e-ic', src: e.iconUrl, alt: '', onerror: (ev) => ev.target.replaceWith(h('span', { class: 'e-ic' })) }) : h('span', { class: 'e-ic' }),
          h('span', { class: 'e-name' }, e.name + (e.stack > 1 ? ` ×${e.stack}` : ''), what ? h('span', { class: 'e-what', text: what }) : null),
          h('span', { class: 'e-left' + (s < 120 ? ' soon' : ''), 'data-ends': e.ends ?? '', text: left(e.ends) }));
      })) : h('p', { class: 'p-note', text: 'None right now. Incense, food and buff items show here when you use them.' }),
      L.rough && effects.length ? h('p', { class: 'p-note', text: 'No day-long item is on, so the times are worked out roughly and may run a little long.' }) : null));
    // the same effects as a compact row of their pictures; hovering one shows what it is (showTip)
    // the top line, always there (not a section): name and level, then the effects as small pictures in a row, right
    // after the level; hovering one shows what it is (showTip)
    const icons = effects.map((e) => {
      const s = e.ends === null || e.ends === undefined ? Infinity : e.ends - now();
      const el = h('span', { class: 'i-fx' + (s < 120 ? ' soon' : ''), role: 'listitem', tabindex: 0, 'data-ends': e.ends ?? '', 'aria-label': `${e.name}, ${left(e.ends)}` },
        e.iconUrl ? h('img', { src: e.iconUrl, alt: '', onerror: (ev) => ev.target.replaceWith(h('span', { class: 'i-none', text: (e.name || '?').charAt(0) })) })
          : h('span', { class: 'i-none', text: (e.name || '?').charAt(0) }),
        e.stack > 1 ? h('span', { class: 'i-stack', text: e.stack }) : null);
      const open = () => showTip(el, e), close = () => hideTip(el);
      el.addEventListener('mouseenter', open); el.addEventListener('focus', open);
      el.addEventListener('mouseleave', close); el.addEventListener('blur', close);
      return el;
    });
    if (v || L.name) out.unshift(h('div', { class: 'v-top' }, h('b', { text: [L.name, v ? `Level ${v.level}` : null].filter(Boolean).join(' · ') }),
      digi ? h('span', { class: 'tag tag-digi', text: 'Digitalized' }) : null,
      icons.length ? h('span', { class: 'i-strip', role: 'list', 'aria-label': 'Effects on you' }, icons) : null));
    // the sections in the player's order, without the hidden ones ("Key stats, ..." above the first stat group shown)
    const hid = hiddenSections(), visible = sectionOrder().filter((id) => sec.has(id) && !hid.has(id));
    const firstStats = visible.find((id) => id.startsWith('g:') || id === 'aff');
    visible.forEach((id) => { if (id === firstStats && sec.has('mode')) out.push(sec.get('mode')); out.push(sec.get(id)); });
    if (!visible.length && sec.size) out.push(h('p', { class: 'p-note', text: 'Every section is hidden. Use Sections above to show them again.' }));
    const top = body.scrollTop;   // a new reading keeps where the player has scrolled to
    body.replaceChildren(...out);
    body.scrollTop = top;
    drawnAt = now();
    // the first full drawing (the key stats are in): the window takes the height that shows all of it
    if (!fitted && L && L.sheet && !L.starting) { fitted = true; fitWindow(); }
  }

  // ---- wiring ----
  $('head').addEventListener('mousedown', (e) => { if (e.button === 0 && !e.target.closest('button')) send('drag'); });
  // Stop asks first whether to keep this moment as a snapshot (the main page takes it: live.rs live_stop_with)
  const ask = (open) => { $('ask').hidden = !open; $('stop').setAttribute('aria-expanded', String(open)); if (open) $('ask-save').focus(); };
  const stopWith = (save) => { ask(false); if (wv) wv.postMessage({ cmd: 'close', save }); else window.close(); };
  $('stop').addEventListener('click', () => ask($('ask').hidden));
  $('ask-save').addEventListener('click', () => stopWith(true));
  $('ask-stop').addEventListener('click', () => stopWith(false));
  $('ask-cancel').addEventListener('click', () => ask(false));
  $('minimize').addEventListener('click', () => send('minimize'));   // to the taskbar; the reading goes on
  $('sections').addEventListener('click', () => toggleEditor());
  // the edges and corners resize the window (the app starts the window's own resize from there)
  document.querySelectorAll('[data-rz]').forEach((g) => g.addEventListener('mousedown', (e) => {
    if (e.button !== 0 || !wv) return;
    e.preventDefault();
    wv.postMessage({ cmd: 'resize', dir: g.dataset.rz });
  }));
  window.addEventListener('keydown', (e) => { if (e.key !== 'Escape') return; if (!$('ask').hidden) ask(false); else if (!$('edit').hidden) toggleEditor(false); });
  // hidden or moved in another BABEL window (the same storage)
  window.addEventListener('storage', (e) => { if (e.key === 'babel-live-order' || e.key === 'babel-live-hidden') { drawEditor(); draw(); } });
  // a reading comes every 2 s: drawn again only when something in it changed (a hover tip stays put)
  let lastText = '';
  if (wv) wv.addEventListener('message', (ev) => {
    if (!ev.data || !ev.data.live) return;
    const text = JSON.stringify({ ...ev.data.live, at: 0 });
    L = ev.data.live;
    if (!L.sheet) fitted = false;   // a new capture (the page stays loaded between them): fit again once it is all in
    if (text !== lastText) { lastText = text; draw(); }
  });
  // every second the times left count down in place; when an effect has ended since the last drawing, all of it again
  // (the effect leaves the list and the totals)
  setInterval(() => {
    const t = now(), ends = [...(L && L.effects || []), ...((L && L.sheet && L.sheet.groups) || []).flatMap((g) => g.rows.flatMap((r) => r.live || []))]
      .map((x) => x.ends).filter((e) => e !== null && e !== undefined);
    if (ends.some((e) => e > drawnAt && e <= t)) { draw(); return; }
    document.querySelectorAll('.e-left[data-ends], .i-fx[data-ends]').forEach((el) => {
      if (el.dataset.ends === '') return;
      const e = Number(el.dataset.ends);
      if (el.classList.contains('e-left')) el.textContent = left(e);
      el.classList.toggle('soon', e - t < 120);
    });
    fillTip();   // an open tooltip's time left counts down too
  }, 1000);
  draw();
  send('ready');

  // the browser preview has no app: a sample reading from the saved page data, and the key stats from the main page
  // that opened this window (its stand-in host posts them here, as the app passes them on)
  if (!wv) {
    const sample = { name: 'Rubito', at: now(), vitals: { level: 97, hp: 980, maxHp: 1141, mp: 201, maxMp: 245, digitalized: new URLSearchParams(location.search).get('digi') === '1' }, effects: [], sheet: null };
    L = sample;
    window.addEventListener('message', (ev) => { if (ev.origin === location.origin && ev.data && ev.data.sheet) { L.sheet = ev.data.sheet; draw(); } });
    fetch('../../data/dash/live.json', { cache: 'no-store' }).then((r) => (r.ok ? r.json() : null)).catch(() => null).then((live) => {
      L.effects = ((live && live.effects) || []).map((e) => ({ ...e, iconUrl: e.icon ? `../../data/dash/skill-icons/${e.icon}.png` : null }));
      L.rough = !!(live && live.rough);
      draw();
    });
  }
})();
