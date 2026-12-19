// Connections: an artist in the middle, the artists around them, and why each
// one is there. Expanding a neighbour adds a few of its own neighbours as an
// outer ring, within a fixed budget. Centring on one opens its own view.
(() => {
  "use strict";
  // The most nodes on the map at once, and how many an expansion may add.
  const BUDGET = 60, EXPAND = 6, PAGE = 16;
  const make = (tag, cls, text) => {
    const el = document.createElement(tag);
    if (cls) el.className = cls;
    if (text != null) el.textContent = text;
    return el;
  };
  const svg = tag => document.createElementNS('http://www.w3.org/2000/svg', tag);
  const initials = name => name.split(/\s+/).filter(Boolean).slice(0, 2).map(w => [...w][0]).join('').toUpperCase();
  const plural = (n, word) => n + ' ' + word + (n === 1 ? '' : 's');
  const kinds = ['artist'];
  const state = node => !node.id ? 'unresolved' : node.saved ? 'saved' : 'stub';

  // Why a neighbour is connected, in a sentence, from the view it came from.
  const explain = (node, from, classes) => {
    const n = node.evidence.length;
    switch (node.class) {
      case 'collaborator':
        return from.title + ' and ' + node.title + ' are credited together on ' + plural(n, 'release') + '.';
      case 'membership':
        return 'A band membership between ' + from.title + ' and ' + node.title + '.';
      case 'related':
        return 'A MusicBrainz relationship between ' + from.title + ' and ' + node.title + '.';
      case 'similar':
        return node.providers.length > 1 && node.id
          ? 'Both services suggest ' + node.title + ' for ' + from.title + ', and point to the same Heya record.'
          : 'A service suggests ' + node.title + ' for ' + from.title + '. Suggestions go one way.';
      default:
        return (classes.find(c => c.key === node.class)?.note || '') + '.';
    }
  };

  window.heyaGraph = (section, signal) => {
    const first = JSON.parse(section.querySelector('.graph-data').textContent);
    const center = first.center;
    const classes = first.classes;
    // A page opened for one kind of evidence, such as similar artists, starts
    // with only that kind shown. The rest stay a click away in the legend.
    const hidden = new Set(section.dataset.only ? classes.map(c => c.key).filter(k => k !== section.dataset.only) : []);
    // Neighbours on the inner ring, and what each expansion added.
    const ring = first.nodes.map(node => ({...node, from: center}));
    const children = new Map();
    let page = 0, selected = center, busy = null;

    const key = make('div', 'graph-key');
    key.setAttribute('role', 'group');
    key.setAttribute('aria-label', 'Kinds of connection');
    for (const c of classes) {
      const label = make('label', 'graph-chip');
      label.dataset.class = c.key;
      label.title = c.note;
      const box = make('input');
      box.type = 'checkbox';
      box.checked = !hidden.has(c.key);
      box.onchange = () => {
        box.checked ? hidden.delete(c.key) : hidden.add(c.key);
        page = 0;
        draw();
      };
      label.append(box, make('i'), make('span', null, c.name), make('small', null, c.total));
      key.append(label);
    }
    const paging = make('div', 'graph-paging');
    const prev = make('button', 'icon-btn', '←');
    const next = make('button', 'icon-btn', '→');
    const shown = make('span');
    prev.type = next.type = 'button';
    prev.setAttribute('aria-label', 'Previous connections');
    next.setAttribute('aria-label', 'More connections');
    prev.onclick = () => { page--; draw(); };
    next.onclick = () => { page++; draw(); };
    paging.append(prev, shown, next);
    const bar = make('div', 'graph-bar');
    bar.append(key, paging);
    const map = make('div', 'graph-map');
    const evidence = make('aside', 'graph-evidence');
    evidence.setAttribute('aria-live', 'polite');
    const body = make('div', 'graph-body');
    body.append(map, evidence);
    section.querySelector('.graph-data').after(bar, body);

    // Classes take turns filling a page, so each page shows some of each, and
    // each class keeps to its own side of the ring.
    const order = key => classes.findIndex(c => c.key === key);
    const visible = () => {
      const lists = classes.filter(c => !hidden.has(c.key)).map(c => ring.filter(n => n.class === c.key));
      const out = [];
      for (let i = 0; lists.some(l => i < l.length); i++) for (const l of lists) if (i < l.length) out.push(l[i]);
      return out;
    };
    const count = () => 1 + visible().length + [...children.values()].reduce((n, list) => n + list.length, 0);

    const button = (node, cls) => {
      const b = make('button', 'graph-node ' + cls);
      b.type = 'button';
      b.dataset.class = node.class;
      b.dataset.kind = node.kind;
      b.dataset.state = state(node);
      if (node.ambiguous) b.dataset.ambiguous = '';
      const face = make('span', 'graph-face');
      if (node.image) {
        const img = make('img');
        img.src = node.image;
        img.alt = '';
        img.loading = 'lazy';
        img.onerror = () => img.replaceWith(make('b', null, initials(node.title)));
        face.append(img);
      } else {
        face.append(make('b', null, initials(node.title)));
      }
      b.append(face, make('span', 'graph-name', node.title), make('small', null, node.summary));
      b.setAttribute('aria-pressed', String(node === selected));
      b.onclick = () => { selected = node; draw(); };
      return b;
    };

    // Places nodes on ellipses around the middle of the map. An expansion
    // pulls the inner ring in to make room for an outer one.
    function draw() {
      const list = visible();
      const pages = Math.max(1, Math.ceil(list.length / PAGE));
      page = Math.min(Math.max(page, 0), pages - 1);
      const inner = list.slice(page * PAGE, page * PAGE + PAGE).sort((a, b) => order(a.class) - order(b.class));
      prev.disabled = page === 0;
      next.disabled = page >= pages - 1;
      shown.textContent = list.length ? (page * PAGE + 1) + '–' + (page * PAGE + inner.length) + ' of ' + list.length : 'None';
      paging.hidden = list.length <= PAGE;
      const outer = inner.some(n => children.get(n.key)?.length);
      // An expansion makes the map taller, so the outer ring has room.
      map.classList.toggle('expanded', outer);
      const [rx, ry] = outer ? [30, 29] : [39, 37];
      const lines = svg('svg');
      lines.setAttribute('viewBox', '0 0 100 100');
      lines.setAttribute('preserveAspectRatio', 'none');
      lines.setAttribute('aria-hidden', 'true');
      lines.classList.add('graph-lines');
      const parts = [lines];
      const edge = (x1, y1, x2, y2, node) => {
        const path = svg('path');
        const mx = (x1 + x2) / 2, my = (y1 + y2) / 2;
        path.setAttribute('d', `M${x1},${y1} Q${mx + (y1 - y2) * 0.12},${my + (x2 - x1) * 0.12} ${x2},${y2}`);
        path.setAttribute('class', 'graph-edge');
        path.dataset.class = node.class;
        if (!node.id) path.dataset.state = 'unresolved';
        if (node === selected) path.dataset.selected = '';
        lines.append(path);
      };
      const place = (el, x, y) => {
        el.style.left = x + '%';
        el.style.top = y + '%';
        parts.push(el);
      };
      inner.forEach((node, i) => {
        // Alternate radii keep neighbouring labels apart.
        const angle = -Math.PI / 2 + (i / inner.length) * Math.PI * 2;
        const near = inner.length > 8 && i % 2 ? 0.74 : 1;
        const x = 50 + Math.cos(angle) * rx * near, y = 50 + Math.sin(angle) * ry * near;
        edge(50, 50, x, y, node);
        place(button(node, 'near'), x, y);
        const added = children.get(node.key) || [];
        added.forEach((child, j) => {
          const spread = (j - (added.length - 1) / 2) * 0.26;
          const cx = 50 + Math.cos(angle + spread) * 46, cy = 50 + Math.sin(angle + spread) * 46;
          edge(x, y, cx, cy, child);
          place(button(child, 'far'), cx, cy);
        });
      });
      place(button(center, 'middle'), 50, 50);
      map.replaceChildren(...parts);
      if (selected !== center && !inner.includes(selected) &&
          ![...children.values()].some(l => l.includes(selected))) selected = center;
      panel();
    }

    function panel() {
      const node = selected;
      const parts = [];
      if (node === center) {
        const total = classes.reduce((n, c) => n + c.total, 0);
        parts.push(make('small', null, 'Connections'), make('h2', null, center.title),
          make('p', null, plural(total, 'connection') + ' from saved catalogue links. Select one to see why it is here.'));
        const list = make('ul');
        for (const c of classes) {
          const li = make('li');
          li.dataset.class = c.key;
          li.append(make('b', null, c.name + ' · ' + c.total), make('span', null, c.note));
          list.append(li);
        }
        parts.push(list);
      } else {
        const from = node.from || center;
        const c = classes.find(c => c.key === node.class);
        parts.push(make('small', null, node.label || (c ? c.name : node.class)), make('h2', null, node.title),
          make('p', null, explain(node, from, classes)));
        const profile = node.evidence.find(item => /^\/catalog\/[a-f0-9-]{36}$/.test(item.href || '') && node.kind === 'artist' &&
          ['membership', 'related'].includes(node.class))?.href || (node.id && '/catalog/' + node.id);
        const notes = [];
        if (!profile) notes.push('This credit has no confirmed artist ID yet.');
        if (node.ambiguous) notes.push('Another record here has the same name and a different ID. They stay apart until a verified link joins them.');
        for (const text of notes) parts.push(make('p', 'graph-note', text));
        const list = make('ul');
        for (const item of node.evidence) {
          const li = make('li');
          if (item.href) {
            const a = make('a', null, item.title);
            a.href = item.href;
            li.append(a);
          } else {
            li.append(make('b', null, item.title));
          }
          for (const line of item.lines) li.append(make('span', null, line));
          list.append(li);
        }
        if (node.evidence.length) parts.push(list);
        const actions = make('div', 'graph-actions');
        if (profile) {
          const open = make('a', 'ghost', 'Open details');
          open.href = profile;
          actions.append(open);
        }
        if (node.id && kinds.includes(node.kind) && node.from === center) {
          const done = children.has(node.key);
          const grow = make('button', 'ghost', done ? 'Collapse' : busy === node ? 'Expanding…' : 'Expand');
          grow.type = 'button';
          grow.disabled = busy === node || (!done && count() >= BUDGET);
          grow.onclick = () => done ? (children.delete(node.key), draw()) : expand(node);
          actions.append(grow);
        }
        if (profile && kinds.includes(node.kind)) {
          const go = make('a', 'action', 'Centre here');
          go.href = profile + '/graph';
          actions.append(go);
        }
        parts.push(actions);
      }
      evidence.replaceChildren(...parts);
    }

    // A second hop: the expanded node's strongest neighbours not shown yet.
    async function expand(node) {
      busy = node;
      panel();
      try {
        const response = await fetch('/catalog/' + node.id + '/graph.json', {signal, headers: {Accept: 'application/json'}});
        if (!response.ok) throw new Error();
        const view = await response.json();
        const seen = new Set([center.key, ...ring.map(n => n.key), ...[...children.values()].flat().map(n => n.key)]);
        const room = Math.max(0, Math.min(EXPAND, BUDGET - count()));
        const added = view.nodes.filter(n => !seen.has(n.key) && !hidden.has(n.class)).slice(0, room)
          .map(n => ({...n, from: view.center, label: view.classes.find(c => c.key === n.class)?.name}));
        for (const c of view.classes) {
          if (!classes.some(k => k.key === c.key)) classes.push({...c, total: 0});
        }
        children.set(node.key, added);
      } catch (error) {
        if (error.name === 'AbortError') return;
        children.delete(node.key);
      } finally {
        busy = null;
      }
      if (!signal.aborted) draw();
    }

    draw();
  };

  // Finding a starting point: saved artists, each opening its own map.
  const startable = new Set(['Artist']);
  window.heyaGraphFind = (form, signal) => {
    const field = form.querySelector('input');
    const list = form.parentElement.querySelector('.graph-found');
    let timer = 0, request = null;
    const find = async () => {
      const query = field.value.trim();
      request?.abort();
      if (query.length < 2) return list.replaceChildren();
      request = new AbortController();
      try {
        const response = await fetch('/catalog/suggest?q=' + encodeURIComponent(query), {signal: request.signal});
        if (!response.ok) throw new Error();
        const data = await response.json();
        const found = data.results.filter(r => startable.has(r.kind) && r.href.startsWith('/catalog/')).slice(0, 8);
        list.replaceChildren(...found.map(r => {
          const li = make('li');
          const a = make('a', 'graph-start');
          a.href = r.href + '/graph';
          a.dataset.kind = 'artist';
          const face = make('span', 'graph-face');
          if (r.image) {
            const img = make('img');
            img.src = r.image;
            img.alt = '';
            face.append(img);
          } else {
            face.append(make('b', null, initials(r.title)));
          }
          const text = make('span');
          text.append(make('b', null, r.title), make('small', null, [r.kind, r.year].filter(Boolean).join(' · ')));
          a.append(face, text);
          li.append(a);
          return li;
        }));
        if (!found.length) list.append(make('li', 'graph-none', 'No saved artist matches.'));
      } catch (error) {
        if (error.name !== 'AbortError') list.replaceChildren(make('li', 'graph-none', 'Search is unavailable right now.'));
      }
    };
    field.addEventListener('input', () => {
      clearTimeout(timer);
      timer = setTimeout(find, 140);
    }, {signal});
    // Enter opens the first match rather than a catalogue search.
    form.addEventListener('submit', event => {
      const first = list.querySelector('a');
      if (!first) return;
      event.preventDefault();
      first.click();
    }, {signal});
  };
})();
