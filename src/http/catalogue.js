(() => {
  "use strict";
  const root = document.documentElement;
  const get = key => { try { return localStorage.getItem('heya.' + key); } catch { return null; } };
  const set = (key, value) => { try { localStorage.setItem('heya.' + key, value); } catch {} };
  root.classList.add('js');
  root.dataset.theme = get('theme') === 'light' ? 'light' : 'dark';
  // iPads call themselves Macs, but Macs have no touch screen.
  const agent = navigator.userAgent;
  root.dataset.system = /Android|iPhone|iPad/.test(agent) || (/Mac/.test(agent) && navigator.maxTouchPoints > 1) ? 'phone'
    : /Windows/.test(agent) ? 'windows' : /Mac/.test(agent) ? 'macos' : /Linux/.test(agent) ? 'linux' : '';
  root.dataset.view = get('view') === 'list' ? 'list' : 'grid';
  // Following a link to a record that is not saved yet starts a lookup. Hold
  // the preview behind a spinner until the record is ready, for up to WAIT ms,
  // rather than show the preview and then the record. CSS applies this only
  // when the page is a preview with a lookup button.
  const WAIT = 2000;
  const awaiting = () => {
    try {
      const intent = JSON.parse(sessionStorage.getItem('heya.open'));
      if (intent?.path === location.pathname && intent.step === 'open' && Date.now() - intent.at < 15000) {
        root.classList.add('awaiting');
      }
    } catch {}
  };
  awaiting();
  // Pictures still on their way when the page is parsed fade in as they arrive.
  // Ones already cached, or arriving right after, simply appear.
  const FADE = '.art img, .gallery img, img.scene, .dock-title img, .ambient img';
  let parsed = Infinity;
  const reveal = img => {
    if (!img.classList.contains('pending')) return;
    if (performance.now() - parsed < 150) {
      img.style.transition = 'none';
      requestAnimationFrame(() => { img.style.transition = ''; });
    }
    img.classList.remove('pending');
  };
  document.addEventListener('load', event => {
    const img = event.target;
    if (!(img instanceof HTMLImageElement)) return;
    reveal(img);
    if (img.classList.contains('title-logo') && img.naturalWidth) img.classList.add('loaded');
  }, true);
  document.addEventListener('error', event => {
    const img = event.target;
    if (!(img instanceof HTMLImageElement)) return;
    if (img.dataset.cover) {
      const cover = img.dataset.cover;
      delete img.dataset.cover;
      img.title = 'Release cover from Cover Art Archive';
      img.src = cover;
      return;
    }
    reveal(img);
    if (img.classList.contains('title-logo')) {
      img.classList.remove('loaded');
      const alternate = img.dataset.alternate;
      if (alternate) {
        delete img.dataset.alternate;
        img.src = alternate;
      } else {
        img.remove();
      }
      return;
    }
    if (img.closest('.gallery, .viewer')) {
      img.alt = 'Artwork unavailable';
      img.classList.add('unavailable');
      return;
    }
    img.hidden = true;
  }, true);
  // Opening a record carries the clicked poster into the record's header, and going
  // back returns it to the list. Only one element may hold the name at a time.
  const handOff = art => {
    for (const el of document.querySelectorAll('.feature .art')) el.style.viewTransitionName = 'none';
    art.style.viewTransitionName = 'poster';
  };
  document.addEventListener('click', event => {
    const art = event.target.closest('a[href^="/catalog/"]')?.querySelector('.art');
    if (art && !event.defaultPrevented && !event.button && !event.metaKey && !event.ctrlKey &&
        !event.shiftKey && !event.altKey) handOff(art);
  });
  addEventListener('pagereveal', event => {
    // Returning to a long list restores the tile that was in view once its rows
    // load. A transition would animate from the wrong place, so skip it.
    if (event.viewTransition && history.state?.spot) {
      event.viewTransition.skipTransition();
      return;
    }
    for (const el of document.querySelectorAll('.art[style]')) el.style.viewTransitionName = '';
    const from = event.viewTransition && window.navigation?.activation?.from?.url;
    if (!from) return;
    const path = new URL(from).pathname;
    const art = path !== location.pathname &&
      [...document.querySelectorAll('a[href^="' + path + '"]')].find(a => !a.closest('.dock'))?.querySelector('.art');
    if (art) handOff(art);
  });
  document.addEventListener('DOMContentLoaded', () => {
    const $ = sel => document.querySelector(sel);
    // A real navigation authorizes one lookup. A release group can also
    // request one edition for its track list. Reloads and previews are reads.
    const remember = (path, step) => {
      try { sessionStorage.setItem('heya.open', JSON.stringify({path, step, at:Date.now()})); } catch {}
    };
    document.addEventListener('click', event => {
      const a = event.target.closest('a');
      if (!a || !event.isTrusted || event.defaultPrevented || event.metaKey || event.ctrlKey ||
          event.shiftKey || event.altKey || a.origin !== location.origin) return;
      if (a.pathname.startsWith('/catalog/') && a.pathname !== location.pathname) remember(a.pathname,'open');
    });
    // A section shortcut, docked or not, opens the section it leads to.
    document.addEventListener('click', event => {
      const a = event.target.closest('a[href^="#rel-"]');
      const section = a && document.getElementById(a.hash.slice(1))?.closest('details');
      if (section) section.open = true;
    });
    // Progress is a passive view of the existing provider jobs. A warm
    // record needs one revision check and no socket.
    function recordProgress(output, signal, alreadyUpdated) {
      const {enrich, revision, language, kind} = output.dataset;
      const locale = language ? '?lang=' + encodeURIComponent(language) : '';
      const artist = kind === 'artist';
      const path = location.pathname + location.search;
      const active = ['waiting', 'fetching', 'retrying'];
      const labels = {ready:'Ready', waiting:'Waiting', fetching:'Fetching', retrying:'Retrying',
        missing:'No match', failed:'Unavailable', partial:'Partial'};
      let socket, poll, finished = false, latest;
      const stop = () => {
        finished = true;
        clearTimeout(deadline);
        clearTimeout(poll);
        socket?.close();
      };
      const deadline = setTimeout(() => finish(true), 30000);
      signal.addEventListener('abort', stop, {once:true});
      const element = (tag, text) => {
        const el = document.createElement(tag);
        el.textContent = text;
        return el;
      };
      function finish(background) {
        if (finished) return;
        stop();
        output.replaceChildren();
        if (!latest || path !== location.pathname + location.search) return;
        const newer = latest.revision > Number(revision);
        if (!background && !newer) return;
        // Never interrupt a filter, a review or a player. Only replace this
        // record once, after all providers and enrichment settle.
        const apply = () => go(path, {mode:'replace', scroll:scrollY, fresh:true, recordRevision:latest.revision});
        if (!background && !alreadyUpdated && !travel && !document.hidden && !location.hash &&
            scrollY < 40 && !document.querySelector('dialog[open], input:focus, select:focus, .synopsis[open]')) {
          apply();
          return;
        }
        if (background) output.append(element('span','Remaining sources will finish in the background.'));
        const button = element('button', newer ? 'Show updated details' : 'Check again');
        button.type = 'button';
        button.onclick = apply;
        output.append(button);
      }
      function update(state) {
        if (finished) return;
        latest = state;
        if (!state.pending) return finish(false);
        const sources = state.providers || [];
        const done = sources.filter(p => !active.includes(p.state)).length;
        const heading = element('div', '');
        heading.className = 'progress-heading';
        heading.setAttribute('role','status');
        heading.append(element('strong', done === sources.length
          ? (artist ? 'Updating artist' : 'Updating details')
          : (artist ? 'Fetching artist details' : 'Fetching details')),
          element('span', sources.length ? done + ' of ' + sources.length + ' checked' : 'Saving'));
        const list = element('ul', '');
        for (const source of sources) {
          const row = element('li', '');
          row.dataset.state = source.state;
          const mark = element('i', source.state === 'ready' ? '✓' : active.includes(source.state) ? '' : '–');
          mark.setAttribute('aria-hidden','true');
          row.append(mark, element('span',source.name), element('small',labels[source.state] || 'Waiting'));
          list.append(row);
        }
        output.replaceChildren(heading, list);
      }
      async function check(first) {
        if (finished) return;
        try {
          const response = await fetch(enrich + locale, {signal, mode:'same-origin', cache:'no-store'});
          if (!response.ok) throw new Error();
          update(await response.json());
          if (finished) return;
          if (first && window.WebSocket) {
            const url = new URL(enrich + '/live' + locale, location.href);
            url.protocol = location.protocol === 'https:' ? 'wss:' : 'ws:';
            socket = new WebSocket(url);
            socket.onmessage = event => update(JSON.parse(event.data));
            socket.onclose = () => { if (!finished) poll = setTimeout(check, 750); };
            return;
          }
        } catch {
          // A proxy may not allow upgrades. Poll the same state until the
          // original deadline, without starting more provider requests.
          if (!latest) return stop();
        }
        if (!finished) poll = setTimeout(check, 1500);
      }
      check(true);
    }
    // Everything tied to one page. A page swapped out in place aborts its signal,
    // which removes its listeners and stops its timers.
    function setup(signal, completedLookup, recordRevision) {
      parsed = performance.now();
      // The packages for this computer come first, also for the keyboard.
      const own = document.querySelector(`.platform[data-system="${root.dataset.system}"]`);
      if (own) own.parentElement.prepend(own);
      const progress = $('[data-enrich]');
      if (progress) recordProgress(progress, signal, recordRevision);
      for (const img of document.querySelectorAll(FADE)) if (!img.complete) img.classList.add('pending');
      const load = $('[data-lookup]');
      // A song shows what is known at once and fills in, so it never waits.
      if (!load?.closest('.feature') || load.closest('.song')) root.classList.remove('awaiting');
      const reveal = () => root.classList.remove('awaiting');
      if (load) load.onclick = async () => {
        if (load.disabled) return;
        const notice = load.nextElementSibling;
        const started = performance.now();
        load.disabled = true;
        notice.textContent = load.dataset.step === 'edition' ? 'Finding tracks…' : 'Looking up details…';
        setTimeout(reveal, WAIT);
        try {
          // Check often while the spinner shows, then back off. A busy queue can
          // take minutes, so keep listening for a while and update in place.
          for (let i=0; performance.now() - started < 600000; i++) {
            const quick = performance.now() - started < WAIT;
            if (i) await new Promise(resolve => setTimeout(resolve, quick ? 250 : Math.min(i * 400, 4000)));
            const response = await fetch(load.dataset.lookup, {
              method: i ? 'GET' : 'POST', mode:'same-origin', referrerPolicy:'same-origin',
              headers: {'X-Heya-Local':'lookup'}, signal:AbortSignal.timeout(10000)
            });
            if (!response.ok) throw new Error();
            const state = await response.json();
            if (signal.aborted) return;
            if (state === 'ready') {
              if (load.dataset.step === 'group') remember(location.pathname,'edition');
              refresh(load.dataset.lookup);
              return;
            }
            if (state !== 'pending') {
              reveal();
              notice.textContent = ({
                no_match: 'This provider has no more details.',
                failed: 'The provider could not supply details. The saved information is still available.',
                paused: 'Provider lookups are paused.',
                full: 'The queue is full. Try again later.'
              })[state] || 'Details are unavailable.';
              load.disabled = false;
              return;
            }
          }
          notice.textContent = 'Still queued. Check back later.';
        } catch {
          notice.textContent = 'Could not reach the catalogue. Try again.';
        }
        reveal();
        load.disabled = false;
      };
      // Viewing an item that is not saved yet loads it, for every visitor. The
      // server limits each visitor and refuses crawlers, so a crawl never
      // fans out into provider lookups. Comparing editions stays a choice.
      try { sessionStorage.removeItem('heya.open'); } catch {}
      if (load && load.dataset.lookup === completedLookup) {
        // An older cached page can outlive its lookup. Never POST it in a loop.
        reveal();
        load.nextElementSibling.textContent = 'Details are ready. Reload to see them.';
      } else if (load && load.dataset.step !== 'compare' && !navigator.webdriver) load.click();


      // The masthead stays pinned. On a record it carries a bar whose chip for
      // the section in view is marked, and the strip slides to keep it visible.
      const mast = $('.mast');
      const strip = $('.dock-jump .tabs');
      const row = strip?.closest('.dock-row');
      let current = null, frame = 0;
      // Phones scroll the whole bar; wider screens scroll only the chips.
      const scroller = () => strip && (getComputedStyle(strip).overflowX === 'visible' ? row : strip);
      const edges = () => {
        for (const el of [strip, row]) el?.classList.remove('more-start', 'more-end');
        const box = scroller();
        if (!box) return;
        box.classList.toggle('more-start', box.scrollLeft > 2);
        box.classList.toggle('more-end', box.scrollLeft + box.clientWidth < box.scrollWidth - 2);
      };
      const measure = () => {
        root.style.setProperty('--mast-rows', $('.bar').offsetHeight + 'px');
        const style = getComputedStyle(mast);
        root.style.setProperty('--mast-h', style.position === 'sticky' ? mast.offsetHeight + parseFloat(style.top) + 'px' : '0px');
      };
      const slide = chip => {
        const box = scroller();
        if (!box) return;
        if (!chip) return box.scrollTo({left: 0, behavior: 'smooth'});
        const outer = box.getBoundingClientRect(), inner = chip.getBoundingClientRect();
        box.scrollBy({left: inner.left - outer.left - (outer.width - inner.width) / 2, behavior: 'smooth'});
      };
      const update = () => {
        frame = 0;
        mast.classList.toggle('scrolled', scrollY > 2);
        if (!strip) return;
        const line = mast.getBoundingClientRect().bottom + 24;
        let now = null;
        for (const a of strip.querySelectorAll('a[href^="#"]')) {
          const section = !a.hidden && document.getElementById(a.hash.slice(1));
          if (section && !section.hidden && section.getBoundingClientRect().top <= line) now = a;
        }
        if (now !== current) {
          current?.removeAttribute('aria-current');
          now?.setAttribute('aria-current', 'location');
          current = now;
          slide(now);
        }
      };
      addEventListener('scroll', () => { if (!frame) frame = requestAnimationFrame(update); }, {passive: true, signal});
      addEventListener('resize', () => {
        measure();
        edges();
      }, {signal});
      for (const el of [strip, row]) el?.addEventListener('scroll', edges, {passive: true});
      $('.dock-title')?.addEventListener('click', event => {
        event.preventDefault();
        scrollTo({top: 0, behavior: 'smooth'});
      });
      measure();
      edges();
      update();
      document.fonts?.ready.then(() => {
        measure();
        edges();
      });

      const review = $('[data-review]');
      if (review) {
        const filter = review.querySelector('input[type=search]');
        const boxes = [...review.querySelectorAll('input[type=checkbox]')];
        const buttons = [...review.querySelectorAll('button')];
        const output = review.querySelector('output');
        const selected = () => boxes.filter(box => box.checked);
        let busy = false;
        const update = () => {
          const n = selected().length;
          const q = filter.value.trim().toLocaleLowerCase();
          let visible = 0;
          review.querySelectorAll('fieldset').forEach(group => {
            group.hidden = !group.textContent.toLocaleLowerCase().includes(q);
            if (!group.hidden) visible++;
          });
          review.querySelector('.review-empty').hidden = visible > 0;
          const hidden = selected().filter(b => b.closest('fieldset').hidden).length;
          output.textContent = n ? n + ' selected' + (hidden ? ' · ' + hidden + ' hidden by filter' : '') : 'Select editions to review';
          buttons.forEach(b => b.disabled = busy || n > 100 || n < (b.value === 'join' ? 2 : 1));
          if (n > 100) output.textContent = 'Select up to 100 editions';
        };
        review.addEventListener('input', update);
        review.addEventListener('submit', async e => {
          e.preventDefault();
          if (busy || !e.submitter || e.submitter.disabled) return;
          const reason = review.elements.reason.value.trim();
          if (!reason) { output.textContent = 'Enter a reason for this change'; return; }
          busy = true;
          update();
          output.textContent = 'Saving…';
          try {
            const response = await fetch(review.dataset.review, {
              method: 'POST', mode: 'same-origin', signal: AbortSignal.timeout(10000),
              headers: {'Content-Type':'application/json', 'X-Heya-Local':'review'},
              body: JSON.stringify({action:e.submitter.value, members:selected().map(b=>b.value), reason}),
            });
            if (!response.ok) throw new Error();
            sessionStorage.setItem('heya.review',location.pathname);
            refresh();
          } catch {
            busy = false;
            update();
            output.textContent = 'Could not confirm the change. Reload to check the editions.';
          }
        });
        update();
        if (sessionStorage.getItem('heya.review') === location.pathname) {
          sessionStorage.removeItem('heya.review');
          review.closest('details').open = true;
          output.textContent = 'Review saved';
        }
      }
      const discography = $('.discography');
      if (discography) {
        const input = discography.querySelector('input');
        const source = discography.querySelector('select');
        const lists = [...document.querySelectorAll('.relation .records')];
        const names = new Set(lists.flatMap(list => [...list.querySelectorAll('[data-provider]')].map(el => el.dataset.provider)));
        for (const name of [...names].sort()) source.add(new Option(name,name));
        const filter = () => {
          const query = input.value.toLocaleLowerCase().trim();
          let total = 0;
          for (const list of lists) {
            const section = list.closest('details');
            const jump = $('.dock-jump a[href="#' + section.id + '"]');
            let count = 0;
            for (const li of list.children) {
              const option = [...li.querySelectorAll('[data-provider]')].find(el => !source.value || el.dataset.provider === source.value);
              const normalized = (li.textContent + ' ' + li.dataset.aliases).normalize('NFKC').toLocaleLowerCase();
              li.hidden = !option || !normalized.includes(query.normalize('NFKC'));
              if (!li.hidden) count++;
            }
            section.hidden = !count;
            if (query || source.value) section.open = true;
            section.querySelector('summary small').textContent = count;
            if (jump) {
              jump.hidden = !count;
              jump.querySelector('small').textContent = count;
            }
            total += count;
          }
          discography.querySelector('output').textContent = total === 0 ? 'No matching releases' :
            total === 1 ? '1 release' : total + ' releases';
          edges();
        };
        source.onchange = input.oninput = filter;
        filter();
      }

      const viewer = $('.viewer');
      if (viewer) {
        const source = $('#art-source');
        const groups = [...document.querySelectorAll('.art-group')];
        const art = [...document.querySelectorAll('.gallery a')];
        let visible = art;
        let current = 0;
        source.onchange = () => {
          for (const a of art) a.hidden = !!source.value && a.dataset.source !== source.value;
          visible = art.filter(a => !a.hidden);
          for (const group of groups) {
            const jump = $('.dock-jump a[href="#' + group.id + '"]');
            const count = group.querySelectorAll('a:not([hidden])').length;
            group.hidden = jump.hidden = !count;
            group.querySelector('h3 small').textContent = jump.querySelector('small').textContent = count;
          }
          $('.art-head small').textContent = visible.length;
          edges();
        };
        source.onchange();
        const [previous, next, close] = viewer.querySelectorAll('button');
        const show = n => {
          current = (n + visible.length) % visible.length;
          const a = visible[current];
          const picture = viewer.querySelector('img');
          picture.classList.remove('unavailable');
          picture.hidden = false;
          picture.src = viewer.querySelector('a').href = a.href;
          picture.alt = a.querySelector('img').alt;
          viewer.querySelector('p').textContent = picture.alt + ' · ' + a.querySelector('small').textContent +
            ' · ' + (current+1) + ' / ' + visible.length;
          previous.disabled = next.disabled = visible.length < 2;
        };
        for (const a of art) a.onclick = e => {
          if (e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
          e.preventDefault();
          show(visible.indexOf(a));
          viewer.showModal();
        };
        close.onclick = () => viewer.close();
        previous.onclick = () => show(current-1);
        next.onclick = () => show(current+1);
        viewer.onkeydown = e => {
          if (e.key === 'ArrowLeft') previous.click();
          if (e.key === 'ArrowRight') next.click();
        };
        viewer.onclick = e => { if (e.target === viewer) viewer.close(); };
      }
      const theme = $('.theme');
      theme.onclick = () => {
        root.dataset.theme = root.dataset.theme === 'dark' ? 'light' : 'dark';
        set('theme', root.dataset.theme);
      };
      const views = document.querySelectorAll('button[data-view]');
      function view(mode) {
        root.dataset.view = mode;
        for (const btn of views) btn.setAttribute('aria-pressed', btn.dataset.view === mode);
      }
      view(root.dataset.view);
      for (const btn of views) btn.onclick = () => {
        view(btn.dataset.view);
        set('view', root.dataset.view);
      };
      const sort = $('.sort');
      if (sort) {
        document.addEventListener('click', event => { if (!sort.contains(event.target)) sort.open = false; }, {signal});
        sort.onfocusout = event => { if (event.relatedTarget && !sort.contains(event.relatedTarget)) sort.open = false; };
      }
      // Search as you type. Suggestions drop from the search field. Enter on a
      // highlighted suggestion opens it, otherwise the form searches as before.
      const form = $('.mast .search');
      if (form) {
        const field = form.querySelector('input');
        const list = document.createElement('div');
        list.className = 'suggest';
        list.id = 'suggest';
        list.hidden = true;
        list.setAttribute('role', 'listbox');
        list.setAttribute('aria-label', 'Suggestions');
        form.append(list);
        field.setAttribute('role', 'combobox');
        field.setAttribute('aria-autocomplete', 'list');
        field.setAttribute('aria-controls', 'suggest');
        field.setAttribute('aria-expanded', 'false');
        let timer = 0, request = null, active = -1, asked = '';
        const options = () => [...list.querySelectorAll('[role=option]')];
        const select = i => {
          const items = options();
          for (const item of items) item.removeAttribute('aria-selected');
          active = i < 0 || !items.length ? -1 : i % items.length;
          if (active < 0) return field.removeAttribute('aria-activedescendant');
          items[active].setAttribute('aria-selected', 'true');
          field.setAttribute('aria-activedescendant', items[active].id);
          items[active].scrollIntoView({block: 'nearest'});
        };
        const show = on => {
          list.hidden = !on;
          field.setAttribute('aria-expanded', on);
          if (!on) select(-1);
        };
        const icon = name => {
          const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
          svg.setAttribute('class', 'icon');
          svg.setAttribute('aria-hidden', 'true');
          const use = document.createElementNS('http://www.w3.org/2000/svg', 'use');
          use.setAttribute('href', '/icons.svg#' + name);
          svg.append(use);
          return svg;
        };
        const highlight = (text, query) => {
          const at = text.toLocaleLowerCase().indexOf(query.toLocaleLowerCase());
          if (at < 0) return document.createTextNode(text);
          const match = document.createElement('mark');
          match.textContent = text.slice(at, at + query.length);
          const out = document.createDocumentFragment();
          out.append(text.slice(0, at), match, text.slice(at + query.length));
          return out;
        };
        const render = ({query, results}) => {
          list.replaceChildren();
          results.forEach((r, i) => {
            const a = document.createElement('a');
            a.href = r.href;
            a.id = 'suggest-' + i;
            a.tabIndex = -1;
            a.setAttribute('role', 'option');
            const art = document.createElement('span');
            art.className = 'art ' + r.shape;
            if (r.image) {
              const img = new Image();
              img.alt = '';
              img.src = r.image;
              art.append(img);
            }
            const text = document.createElement('span');
            const title = document.createElement('b');
            const meta = document.createElement('small');
            title.append(highlight(r.title, query));
            meta.textContent = [r.kind, r.year, r.context].filter(Boolean).join(' · ');
            text.append(title, meta);
            a.append(art, text);
            list.append(a);
          });
          if (!results.length) {
            const empty = document.createElement('p');
            empty.className = 'suggest-empty';
            empty.textContent = 'No saved titles match \u201c' + query + '\u201d.';
            list.append(empty);
          }
          const all = document.createElement('a');
          all.className = 'suggest-all';
          all.href = '/catalog?q=' + encodeURIComponent(query);
          all.id = 'suggest-all';
          all.tabIndex = -1;
          all.setAttribute('role', 'option');
          all.append('Search the catalogue for \u201c' + query + '\u201d', icon('go'));
          list.append(all);
          show(true);
        };
        const lookup = async () => {
          const query = field.value.trim();
          if (query === asked) return;
          asked = query;
          request?.abort();
          if (query.length < 2) {
            show(false);
            list.replaceChildren();
            return;
          }
          request = new AbortController();
          form.classList.add('busy');
          try {
            const response = await fetch('/catalog/suggest?q=' + encodeURIComponent(query), {signal: request.signal});
            if (!response.ok) throw new Error();
            render(await response.json());
          } catch (error) {
            if (error.name !== 'AbortError') asked = '';
          } finally {
            form.classList.remove('busy');
          }
        };
        field.addEventListener('input', () => {
          clearTimeout(timer);
          timer = setTimeout(lookup, 110);
        });
        field.addEventListener('focus', () => { if (list.childElementCount && field.value.trim().length > 1) show(true); });
        field.addEventListener('keydown', event => {
          if (list.hidden) {
            if (event.key === 'ArrowDown' && list.childElementCount) {
              event.preventDefault();
              show(true);
            }
            return;
          }
          const count = options().length;
          if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
            event.preventDefault();
            const down = event.key === 'ArrowDown';
            select(active < 0 ? (down ? 0 : count - 1) : (active + (down ? 1 : count - 1)) % count);
          } else if (event.key === 'Enter' && active >= 0) {
            event.preventDefault();
            options()[active].click();
          } else if (event.key === 'Escape') {
            event.preventDefault();
            show(false);
          }
        });
        list.addEventListener('pointermove', event => {
          const item = event.target.closest('[role=option]');
          if (item) select(options().indexOf(item));
        });
        document.addEventListener('pointerdown', event => { if (!form.contains(event.target)) show(false); }, {signal});
        form.addEventListener('focusout', event => { if (!form.contains(event.relatedTarget)) show(false); });
      }
      const input = $('.mb-search input') || $('.search input');
      document.addEventListener('keydown', event => {
        if (event.key === '/' && input && !event.target.matches('input,textarea,select,[contenteditable]') &&
            !event.altKey && !event.ctrlKey && !event.metaKey) {
          event.preventDefault();
          input.focus();
          input.select();
        } else if (event.key === 'Escape' && sort?.open) {
          sort.open = false;
          sort.querySelector('summary').focus();
        }
      }, {signal});
      const slider = $('.spotlight');
      if (slider && $('.slides-nav')) {
        const slides = [...slider.querySelectorAll('.slide')];
        const dots = [...slider.querySelectorAll('[data-offset]')];
        let current = 0;
        const ambient = $('.ambient img');
        // Slides stack and cross-fade. The others stay out of the tab order.
        const place = () => slides.forEach((s, i) => {
          s.classList.toggle('off', i !== current);
          s.inert = i !== current;
          s.hidden = false;
          dots[i].setAttribute('aria-pressed', i === current);
        });
        place();
        // The active dot fills over a few seconds and pauses on hover or focus.
        // When it is full, move on. Reduced motion has no fill, so no autoplay.
        slider.addEventListener('animationend', event => {
          if (event.animationName === 'progress') show(current + 1);
        });
        function show(n) {
          current = (n + slides.length) % slides.length;
          place();
          // The ambient light fades out, then follows the new slide.
          const scene = slides[current].querySelector('.scene')?.getAttribute('src');
          if (ambient && scene && ambient.getAttribute('src') !== scene) {
            ambient.classList.add('pending');
            setTimeout(() => { ambient.src = scene; }, 400);
          }
        }
        $('.prev').onclick = () => show(current - 1);
        $('.next').onclick = () => show(current + 1);
        dots.forEach((d,i)=> d.onclick = () => show(i));
        slider.onkeydown = e => {
          if (e.key === 'ArrowRight' || e.key === 'ArrowLeft') {
            show(current + (e.key === 'ArrowRight' ? 1 : -1));
            if (dots[current].offsetWidth) dots[current].focus({preventScroll:true});
            else slider.querySelector(".next").focus({preventScroll:true});
          }
        };
        let start;
        slider.addEventListener('touchstart', event => { start = event.touches[0]; }, {passive:true});
        slider.addEventListener('touchend', event => {
          if (!start) return;
          const dx = event.changedTouches[0].clientX - start.clientX;
          const dy = event.changedTouches[0].clientY - start.clientY;
          if (Math.abs(dx) > Math.max(50, Math.abs(dy)*1.6)) show(current + (dx<0 ? 1 : -1));
        }, {passive:true});
      }
      for (const tabs of document.querySelectorAll('.tabs')) {
        const active = tabs.querySelector('[aria-current]');
        if (active) tabs.scrollLeft = Math.max(0, active.getBoundingClientRect().left - tabs.getBoundingClientRect().left - 30);
      }
      // The status page refreshes itself every few seconds while it is visible.
      const board = $('.status-grid');
      if (board) {
        const live = $('[data-live]');
        const liveText = live.querySelector('[data-live-text]');
        const feed = $('.feed');
        const local = 'local' in feed.dataset;
        const emptyFeed = feed.querySelector('.feed-empty');
        const history = [];
        let seen = new Set();
        let primed = false, timer = 0, checking = false;
        const number = n => typeof n === 'number' ? n.toLocaleString() : n;
        const bytes = n => {
          const units = ['B', 'KB', 'MB', 'GB', 'TB'];
          let i = 0;
          while (n >= 1024 && i < units.length - 1) { n /= 1024; i++; }
          return (i ? n.toFixed(1) : n) + ' ' + units[i];
        };
        const put = (el, text) => {
          if (!el || el.textContent === String(text)) return;
          el.textContent = text;
          el.classList.remove('bump');
          void el.offsetWidth;
          el.classList.add('bump');
        };
        const ago = at => {
          const s = Math.max(0, Math.round((Date.now() - Date.parse(at)) / 1000));
          return s < 60 ? s + 's ago' : s < 3600 ? Math.floor(s / 60) + 'm ago' : Math.floor(s / 3600) + 'h ago';
        };
        const card = provider => document.querySelector('.queue-card[data-provider="' + CSS.escape(provider) + '"]');
        const spark = () => {
          const max = Math.max(1, ...history);
          const line = history.map((v, i) => (i ? 'L' : 'M') + (i * 120 / Math.max(1, history.length - 1)).toFixed(1) +
            ' ' + (30 - v / max * 26).toFixed(1)).join('');
          $('.spark-line').setAttribute('d', line);
          $('.spark-fill').setAttribute('d', history.length > 1 ? line + 'L120 32L0 32Z' : '');
        };
        const stats = data => {
          const values = {
            catalog: data.catalog, queue: data.queue, movies: data.movies,
            deferred: data.providers.reduce((n, p) => n + p.deferred, 0),
          };
          const cache = data.image_cache;
          if (cache) {
            const total = cache.hits + cache.misses;
            values.image_cache = {
              size: bytes(cache.bytes) + ' of ' + bytes(cache.limit_bytes),
              rate: total ? Math.round(cache.hits * 100 / total) + '%' : '–',
            };
            for (const row of document.querySelectorAll('[data-image-cache]')) row.hidden = false;
          }
          for (const el of document.querySelectorAll('[data-stat]')) {
            const value = el.dataset.stat.split('.').reduce((v, k) => v?.[k], values);
            if (value !== undefined) put(el, number(value));
          }
          for (const p of data.providers) {
            const el = card(p.provider);
            if (!el) continue;
            el.dataset.state = p.status;
            put(el.querySelector('[data-field=state]'), p.status_label);
            put(el.querySelector('[data-field=note]'), p.note);
            const due = el.querySelector('[data-field=due]');
            if (due) due.replaceChildren(...(p.due || []).map(group => {
              const line = document.createElement('div');
              line.textContent = group.label.replace(String(group.count), number(group.count));
              return line;
            }));
            put(el.querySelector('[data-field=success]'), p.last_success?.replace('T',' ').replace('Z',' UTC') || 'None recorded');
            for (const field of ['pending', 'deferred', 'failed', 'starts_today', 'matches_today', 'misses_today', 'failures_today']) {
              put(el.querySelector('[data-field=' + field + ']'), number(p[field]));
            }
            const bar = el.querySelector('[data-field=quota-bar]');
            if (bar && p.quota_limit) {
              bar.setAttribute('width', Math.min(100, Math.round(p.quota_used * 100 / p.quota_limit)));
              put(el.querySelector('[data-field=quota-text]'), number(p.quota_used) + ' of ' + number(p.quota_limit) +
                (p.quota_period === 'rolling_day' ? ' in the last 24 hours' : ' this month (UTC)') +
                (p.quota_remaining === 0 && p.next_credit_seconds > 0 ? ' · next in ' + p.next_credit_seconds + 's' : ''));
            }
          }
          for (const task of data.schedules || []) {
            const row = document.querySelector('[data-schedule="' + CSS.escape(task.name) + '"]');
            if (!row) continue;
            put(row.querySelector('[data-cron]'), task.expression);
            put(row.querySelector('[data-last]'), task.last_run || '—');
            put(row.querySelector('[data-next]'), task.next_run || 'Paused');
            put(row.querySelector('[data-result]'), task.state || 'No runs');
          }
          history.push(data.queue.waiting + data.queue.running);
          if (history.length > 40) history.shift();
          spark();
        };
        const activity = data => {
          for (const [key, value] of Object.entries(data.throughput)) put($('[data-stat="activity.' + key + '"]'), number(value));
          if (!data.jobs.length && emptyFeed) {
            seen.clear();
            feed.replaceChildren(emptyFeed);
            return;
          }
          const current = new Set();
          feed.replaceChildren(...data.jobs.map(job => {
            const key = [job.at, job.provider, job.kind, job.entity_id, job.state].join('|');
            const li = document.createElement('li');
            li.className = 'feed-item';
            li.dataset.state = job.state;
            if (primed && !seen.has(key) && job.state !== 'running') li.classList.add('new');
            current.add(key);
            const mark = card(job.provider)?.querySelector('.mark');
            li.append(mark ? mark.cloneNode(true) : document.createElement('span'));
            const text = document.createElement('div');
            const title = document.createElement(local && job.entity_id ? 'a' : 'b');
            if (title.href !== undefined) title.href = '/catalog/' + job.entity_id;
            const kind = job.kind.replaceAll('_', ' ').replace(/^./, c => c.toUpperCase());
            const state = {completed: 'Completed', running: 'Running', discarded: 'Failed', retryable: 'Retry scheduled'};
            const result = job.error?.replaceAll('_', ' ') || state[job.state] || job.state;
            title.textContent = job.title || kind;
            const meta = document.createElement('small');
            meta.textContent = [card(job.provider)?.querySelector('.q-name b')?.textContent || job.provider,
              job.title ? kind : null, result, job.duration_ms != null ? job.duration_ms + ' ms' : null]
              .filter(Boolean).join(' · ');
            text.append(title, meta);
            const time = document.createElement('time');
            time.dateTime = job.at;
            time.title = new Date(job.at).toLocaleString();
            time.textContent = ago(job.at);
            li.append(text, time);
            return li;
          }));
          seen = current;
        };
        const tick = async () => {
          clearTimeout(timer);
          if (document.hidden || signal.aborted || checking) return;
          checking = true;
          const timeout = AbortSignal.timeout(8000);
          const request = AbortSignal.any ? AbortSignal.any([signal, timeout]) : timeout;
          const [s, a] = await Promise.allSettled(['/stats', '/stats/activity'].map(url =>
            fetch(url, {signal: request}).then(r => r.ok ? r.json() : Promise.reject())));
          checking = false;
          if (signal.aborted || document.hidden) return;
          if (s.status === 'fulfilled') stats(s.value);
          if (a.status === 'fulfilled') activity(a.value);
          const ok = s.status === 'fulfilled' && a.status === 'fulfilled';
          live.classList.toggle('offline', !ok);
          liveText.textContent = ok ? 'Live' : s.status === 'fulfilled' ? 'Activity delayed' : 'Reconnecting…';
          primed = true;
          timer = setTimeout(tick, 4000);
        };
        document.addEventListener('visibilitychange', tick, {signal});
        signal.addEventListener('abort', () => clearTimeout(timer));
        tick();
      }

      // Long lists arrive with their first tiles and their total. The rest are
      // placeholders sized from the total, so the scrollbar is right from the
      // start. Blocks of whole rows load as they near the viewport, and turn
      // back into placeholders of their measured height when far from it.
      const line = () => parseFloat(getComputedStyle(root).getPropertyValue('--mast-h')) || 0;
      // Keep what the viewer is looking at in place while blocks change size.
      // Browsers that anchor scrolling themselves leave nothing to correct.
      const keep = () => {
        // A tile makes a good anchor. A gap between tiles hits the list itself,
        // which does not move when a block above it changes height.
        let el = null;
        for (const y of [12, 60, 140]) {
          for (const x of [0.5, 0.3, 0.7, 0.15, 0.85]) {
            el = document.elementFromPoint(innerWidth * x, line() + y)?.closest('li[data-i]');
            if (el) break;
          }
          if (el) break;
        }
        el ??= document.elementFromPoint(innerWidth / 2, line() + 12);
        const top = el?.getBoundingClientRect().top;
        return () => {
          if (!el?.isConnected) return;
          const moved = el.getBoundingClientRect().top - top;
          if (Math.abs(moved) > 0.5) scrollBy(0, moved);
        };
      };
      const virtual = list => {
        const total = Number(list.dataset.total);
        const base = list.dataset.more;
        const initial = list.children.length;
        if (!base || !initial || !(total > initial)) return null;
        const items = new Map();
        [...list.children].forEach((li, i) => {
          li.dataset.i = i;
          items.set(i, li);
        });
        let per = 1, pitch = 0, blocks = [], frame = 0, loading = 0;
        const columns = () => {
          const style = getComputedStyle(list);
          return style.display === 'grid' ? style.gridTemplateColumns.split(' ').filter(Boolean).length : 1;
        };
        const gap = () => parseFloat(getComputedStyle(list).rowGap) || 0;
        // The distance from one row to the next, from tiles on the page.
        const measure = () => {
          const shown = [...items.values()].filter(li => li.isConnected);
          if (!shown.length) return;
          const first = shown[0].getBoundingClientRect();
          const next = shown.find(li => li.getBoundingClientRect().top > first.top + 1);
          pitch = next ? next.getBoundingClientRect().top - first.top : first.height + gap();
        };
        const placeholder = block => {
          const li = document.createElement('li');
          li.className = 'shelf-gap';
          li.setAttribute('aria-hidden', 'true');
          const rows = Math.ceil((block.end - block.start) / per);
          li.style.height = (block.height ?? Math.max(0, rows * pitch - gap())) + 'px';
          return li;
        };
        // Lay the list out in blocks of whole rows. Complete blocks stay; the
        // rest become placeholders and load whole.
        const build = () => {
          per = columns();
          measure();
          const size = per * Math.max(1, Math.floor(initial / per));
          const parts = [];
          blocks = [];
          for (let start = 0; start < total; start += size) {
            const block = {start, end: Math.min(total, start + size), el: null, height: null, busy: null};
            let whole = true;
            for (let i = block.start; i < block.end && whole; i++) whole = items.has(i);
            if (whole) {
              for (let i = block.start; i < block.end; i++) parts.push(items.get(i));
            } else {
              for (let i = block.start; i < block.end; i++) items.delete(i);
              block.el = placeholder(block);
              parts.push(block.el);
            }
            blocks.push(block);
          }
          list.replaceChildren(...parts);
        };
        const range = block => {
          if (block.el) return block.el.getBoundingClientRect();
          const top = items.get(block.start).getBoundingClientRect().top;
          let bottom = top;
          for (let i = Math.max(block.start, block.end - per); i < block.end; i++) {
            bottom = Math.max(bottom, items.get(i).getBoundingClientRect().bottom);
          }
          return {top, bottom};
        };
        const unload = block => {
          const {top, bottom} = range(block);
          block.height = bottom - top;
          const restore = keep();
          block.el = placeholder(block);
          items.get(block.start).before(block.el);
          for (let i = block.start; i < block.end; i++) {
            items.get(i).remove();
            items.delete(i);
          }
          restore();
        };
        const load = block => {
          if (!block.el) return Promise.resolve();
          block.busy ??= (async () => {
            loading++;
            try {
              const response = await fetch(base + (base.includes('?') ? '&' : '?') +
                'offset=' + block.start + '&limit=' + (block.end - block.start), {signal, headers: {Accept: 'text/html'}});
              if (!response.ok) throw new Error();
              const template = document.createElement('template');
              template.innerHTML = await response.text();
              if (signal.aborted || !block.el?.isConnected) return;
              const fresh = [...template.content.children];
              // A list that changed since the page loaded still lines up.
              while (fresh.length < block.end - block.start) {
                const empty = document.createElement('li');
                empty.className = 'shelf-gap';
                fresh.push(empty);
              }
              fresh.length = block.end - block.start;
              fresh.forEach((li, n) => {
                li.dataset.i = block.start + n;
                items.set(block.start + n, li);
                for (const img of li.querySelectorAll('img')) if (!img.complete) img.classList.add('pending');
              });
              const restore = keep();
              block.el.replaceWith(...fresh);
              block.el = null;
              restore();
            } catch {
              // The placeholder stays, and the next scroll tries again.
            } finally {
              loading--;
              block.busy = null;
              schedule();
            }
          })();
          return block.busy;
        };
        const update = () => {
          frame = 0;
          const view = innerHeight;
          for (const block of blocks) {
            const {top, bottom} = range(block);
            if (block.el) {
              if (bottom > -view * 1.5 && top < view * 2.5 && loading < 3) load(block);
            } else if (bottom < -view * 4 || top > view * 5) {
              unload(block);
            }
          }
        };
        const schedule = () => {
          if (!frame && !signal.aborted) frame = requestAnimationFrame(update);
        };
        build();
        addEventListener('scroll', schedule, {passive: true, signal});
        // A new column count, from a resize or the list view, lays it out again.
        const watch = new ResizeObserver(() => {
          if (columns() !== per) {
            const restore = keep();
            build();
            restore();
          }
          schedule();
        });
        watch.observe(list);
        signal.addEventListener('abort', () => {
          watch.disconnect();
          cancelAnimationFrame(frame);
        });
        return {
          // The first tile in view, and how far down the screen it is.
          spot() {
            for (const block of blocks) {
              if (block.el) continue;
              const {top, bottom} = range(block);
              if (bottom <= line() || top > innerHeight) continue;
              for (let i = block.start; i < block.end; i++) {
                const box = items.get(i).getBoundingClientRect();
                if (box.bottom > line()) return {i, offset: box.top};
              }
            }
            return null;
          },
          // A tile by index, once its block has loaded.
          async reveal(i) {
            const block = blocks.find(b => i >= b.start && i < b.end);
            if (!block) return null;
            if (block.el) {
              block.el.scrollIntoView({block: 'start'});
              await load(block);
            }
            return items.get(i) || null;
          },
        };
      };
      // Connection maps draw themselves from the data sent with the page.
      for (const section of document.querySelectorAll('[data-graph]')) window.heyaGraph?.(section, signal);
      for (const form of document.querySelectorAll('.graph-find')) window.heyaGraphFind?.(form, signal);
      const shelves = [...document.querySelectorAll('ul.shelf[data-more][data-total]')].map(virtual).filter(Boolean);
      if (shelves.length) {
        // Back and forward return to the same tile, even before the
        // placeholders above it have their real heights.
        history.scrollRestoration = 'manual';
        const where = () => {
          for (const [list, shelf] of shelves.entries()) {
            const spot = shelf.spot();
            if (spot) return {list, ...spot};
          }
          return null;
        };
        let saving = 0;
        const save = () => {
          clearTimeout(saving);
          try { history.replaceState({...history.state, scroll: scrollY, spot: where()}, ''); } catch {}
        };
        addEventListener('scroll', () => {
          clearTimeout(saving);
          saving = setTimeout(save, 250);
        }, {passive: true, signal});
        addEventListener('pagehide', save, {signal});
        signal.addEventListener('abort', () => clearTimeout(saving));
        const state = history.state;
        if (state?.spot && shelves[state.spot.list]) {
          scrollTo(0, state.scroll || 0);
          shelves[state.spot.list].reveal(state.spot.i).then(li => {
            if (li && !signal.aborted) scrollBy(0, li.getBoundingClientRect().top - state.spot.offset);
          });
        } else if (state?.scroll) {
          scrollTo(0, state.scroll);
        }
      }
    }
    // Play looks the track up on YouTube and plays the full song in a visible
    // player, as ListenBrainz does. Without a match it falls back to the Deezer
    // preview. Albums and artists play as a list. Nothing is requested until a
    // button is pressed, only one player ever exists, and nothing is kept.
    const LOOKUP_WAIT = 15000;
    const YOUTUBE = 'https://www.youtube-nocookie.com';
    let media = null, pressed = null, request = 0, bar = null, queue = null, loaded = null, marked = null;
    const glyph = name => '<svg class="icon" aria-hidden="true"><use href="/icons.svg#' + name + '"/></svg>';
    const clock = t => Number.isFinite(t) ? Math.floor(t / 60) + ':' + String(Math.floor(t % 60)).padStart(2, '0') : '0:00';
    const playable = id => /^[A-Za-z0-9_-]{11}$/.test(id || '');
    const mark = state => {
      marked = state;
      if (!pressed) return;
      if (state) pressed.dataset.state = state; else delete pressed.dataset.state;
      pressed.setAttribute('aria-pressed', state === 'playing');
      // The row's button turns into a pause button while its track plays.
      const icon = pressed.querySelector('svg');
      if (icon) icon.outerHTML = glyph(state === 'playing' ? 'pause' : 'play');
      const label = pressed.querySelector('.label');
      if (label) label.textContent = state === 'playing' ? 'Pause' : 'Play';
    };
    const player = () => {
      if (bar) return bar;
      bar = document.createElement('div');
      bar.className = 'player';
      bar.hidden = true;
      bar.setAttribute('role', 'region');
      bar.setAttribute('aria-label', 'Player');
      bar.innerHTML = '<div class="player-video" hidden></div>' +
        '<div class="player-controls"><button type="button" class="player-prev" aria-label="Previous track">' + glyph('left') + '</button>' +
        '<button type="button" class="player-toggle" aria-label="Play">' + glyph('play') + '</button>' +
        '<button type="button" class="player-next" aria-label="Next track">' + glyph('right') + '</button></div>' +
        '<div class="player-main"><div class="player-info"><a class="player-title"></a><div class="player-by">' +
        '<small><a class="player-artist"></a><span class="player-source"></span></small>' +
        '<button type="button" class="player-alt" hidden>30s preview</button></div></div>' +
        '<div class="player-track"><span class="player-now">0:00</span>' +
        '<input type="range" class="player-seek" min="0" max="30" step="0.1" value="0" aria-label="Seek">' +
        '<span class="player-end">0:00</span></div><p class="player-status" role="status" aria-live="polite"></p>' +
        '<p class="player-queue"></p></div><div class="player-side">' +
        '<button type="button" class="player-close" aria-label="Close player">' + glyph('close') + '</button>' +
        '<a class="player-watch" hidden target="_blank" rel="noopener noreferrer" aria-label="Open on YouTube" title="Open on YouTube">' +
        '<svg aria-hidden="true"><use href="/providers.svg#site-youtube"/></svg></a></div>';
      document.body.append(bar);
      const seek = bar.querySelector('.player-seek');
      bar.querySelector('.player-toggle').onclick = () => {
        if (media) media.paused ? media.play() : media.pause();
      };
      bar.querySelector('.player-prev').onclick = () => queue && playAt(queue.index - 1);
      bar.querySelector('.player-next').onclick = () => queue && playAt(queue.index + 1);
      bar.querySelector('.player-close').onclick = close;
      // Play the Deezer preview instead of the YouTube match, on request.
      bar.querySelector('.player-alt').onclick = () => {
        if (!loaded?.preview) return;
        const token = ++request;
        halt();
        mark('loading');
        clip(loaded, token).catch(() => token === request && fail('Could not reach the catalogue. Try again.'));
      };
      seek.oninput = () => { if (media && Number.isFinite(media.duration)) media.seek(Number(seek.value)); };
      bar.onkeydown = event => { if (event.key === 'Escape') close(); };
      return bar;
    };
    // The title and artist link to their pages when those are known.
    const link = (a, href) => href ? a.setAttribute('href', href) : a.removeAttribute('href');
    const status = text => {
      player().querySelector('.player-status').textContent = text;
      bar.classList.toggle('has-status', !!text);
    };
    const show = track => {
      const panel = player();
      loaded = track;
      panel.hidden = false;
      panel.querySelector('.player-watch').hidden = true;
      panel.querySelector('.player-alt').hidden = true;
      const title = panel.querySelector('.player-title');
      title.textContent = track.title || 'Track';
      link(title, track.href);
      panel.querySelector('.player-end').textContent = '0:00';
      report.time(0, NaN);
      panel.classList.toggle('has-queue', !!queue);
      const line = panel.querySelector('.player-queue');
      if (queue) {
        const after = queue.tracks[queue.index + 1];
        line.textContent = 'Track ' + (queue.index + 1) + ' of ' + queue.tracks.length + (after ? ' · Next: ' + after.title : '');
        panel.querySelector('.player-prev').disabled = queue.index === 0;
        panel.querySelector('.player-next').disabled = queue.index >= queue.tracks.length - 1;
      } else {
        line.textContent = '';
      }
    };
    const source = (track, text) => {
      const artist = bar.querySelector('.player-artist');
      artist.textContent = track.artist || '';
      link(artist, track.artistHref || track.artist_href);
      bar.querySelector('.player-source').textContent = track.artist && text ? ' · ' + text : text || '';
    };
    const paint = () => {
      const toggle = bar.querySelector('.player-toggle');
      const on = media && !media.paused;
      toggle.innerHTML = glyph(on ? 'pause' : 'play');
      toggle.setAttribute('aria-label', on ? 'Pause' : 'Play');
      bar.classList.toggle('is-playing', !!on);
    };
    // Both sources report through these, so the bar does not care which one plays.
    const report = {
      time(current, duration) {
        const seek = player().querySelector('.player-seek');
        if (Number.isFinite(duration) && duration > 0) {
          seek.max = duration;
          bar.querySelector('.player-end').textContent = clock(duration);
        }
        seek.value = current;
        bar.querySelector('.player-now').textContent = clock(current);
      },
      state(state) {
        if (state === 'playing') status('');
        if (state === 'ended' && queue && !queue.stopped) return playAt(queue.index + 1);
        mark(state === 'ended' ? null : state);
        paint();
      },
    };
    const halt = () => {
      media?.stop();
      media = null;
      const box = bar?.querySelector('.player-video');
      box?.replaceChildren();
      box?.setAttribute('hidden', '');
      bar?.classList.remove('has-video');
      mark(null);
    };
    function close() {
      request++;
      if (queue) queue.stopped = true;
      queue = null;
      halt();
      pressed = loaded = null;
      if (bar) bar.hidden = true;
    }
    document.addEventListener('heya:player-stop', close);
    // A page swapped in has its own buttons. Mark the one for what is playing.
    function relink() {
      if (!loaded) return;
      const key = loaded.youtube ? '[data-youtube="' + CSS.escape(loaded.youtube) + '"]' :
        loaded.preview ? '[data-preview="' + CSS.escape(loaded.preview) + '"]' : null;
      pressed = key && document.querySelector(':is(.track-preview,.song-play)' + key);
      if (pressed && marked) mark(marked);
    }
    const fail = text => {
      halt();
      status(text);
      paint();
    };
    // POST once, then poll with GET until the server answers, gives up or the
    // request is no longer wanted.
    const lookup = async (url, header, alive) => {
      const started = performance.now();
      for (let i = 0; ; i++) {
        if (i) await new Promise(resolve => setTimeout(resolve, 800));
        if (!alive()) return null;
        const response = await fetch(url, {
          method: i ? 'GET' : 'POST', mode: 'same-origin', referrerPolicy: 'same-origin',
          headers: {'X-Heya-Local': header}, signal: AbortSignal.timeout(10000),
        });
        if (!alive()) return null;
        if (!response.ok) throw new Error();
        const data = await response.json();
        if (data.state !== 'pending') return data;
        if (performance.now() - started > LOOKUP_WAIT) return {state: 'slow'};
      }
    };
    // One track's YouTube match: {video, channel}, {state} when there is none,
    // or null when the lookup was cancelled.
    const match = async (track, alive) => {
      if (!track.youtube) return {state: 'missing'};
      const data = await lookup(track.youtube, 'youtube', alive).catch(() => ({state: 'failed'}));
      if (!data) return null;
      return data.state === 'ready' && playable(data.video) ? {video: data.video, channel: data.channel} : {state: data.state};
    };
    const fromAudio = (url, alive) => {
      const sound = new Audio();
      sound.addEventListener('timeupdate', () => alive() && report.time(sound.currentTime, sound.duration));
      sound.addEventListener('loadedmetadata', () => alive() && report.time(sound.currentTime, sound.duration));
      sound.addEventListener('play', () => alive() && report.state('playing'));
      sound.addEventListener('pause', () => alive() && !sound.ended && report.state('paused'));
      sound.addEventListener('ended', () => alive() && report.state('ended'));
      sound.addEventListener('error', () => alive() && fail('The preview could not be played.'));
      sound.src = url;
      return {
        get paused() { return sound.paused; },
        get duration() { return sound.duration; },
        play() {
          // A long wait can outlast the click's permission to start audio.
          sound.play().catch(error => {
            if (!alive() || error.name !== 'NotAllowedError') return;
            report.state('paused');
            status('Press play to start.');
          });
        },
        pause: () => sound.pause(),
        seek: t => { sound.currentTime = t; },
        stop() { sound.pause(); sound.removeAttribute('src'); sound.load(); },
      };
    };
    // The embed is driven over YouTube's postMessage protocol, so no YouTube
    // script runs on this page. YouTube's terms require the player to stay visible.
    const fromYouTube = (video, alive, unplayable) => {
      const frame = document.createElement('iframe');
      frame.title = 'YouTube player';
      frame.allow = 'autoplay; encrypted-media; fullscreen; picture-in-picture';
      frame.allowFullscreen = true;
      frame.referrerPolicy = 'strict-origin-when-cross-origin';
      frame.src = YOUTUBE + '/embed/' + video + '?enablejsapi=1&autoplay=1&playsinline=1&rel=0&origin=' + encodeURIComponent(location.origin);
      const box = bar.querySelector('.player-video');
      box.replaceChildren(frame);
      box.removeAttribute('hidden');
      bar.classList.add('has-video');
      const info = {paused: true, duration: NaN, ready: false, started: false};
      const send = (func, args = []) => frame.contentWindow?.postMessage(JSON.stringify({event: 'command', func, args}), YOUTUBE);
      const states = {0: 'ended', 1: 'playing', 2: 'paused'};
      // A browser that blocks autoplay leaves the embed cued. Ask for a press.
      let blocked = 0;
      // An embed that never answers (blocked by an extension, say) is given up on.
      const silent = setTimeout(() => !info.ready && alive() && unplayable(), 8000);
      const listen = event => {
        if (event.origin !== YOUTUBE || event.source !== frame.contentWindow || !alive()) return;
        let data;
        try { data = JSON.parse(event.data); } catch { return; }
        if (data.event === 'onReady' && !info.ready) {
          info.ready = true;
          clearTimeout(silent);
          blocked = setTimeout(() => {
            if (info.started || !alive()) return;
            report.state('paused');
            status('Press play to start.');
          }, 3000);
        }
        // 2: bad ID, 5: HTML5 error, 100: removed, 101 and 150: embedding not
        // allowed, 153: the embed was refused for its referrer.
        if (data.event === 'onError') return unplayable();
        const detail = data.event === 'infoDelivery' ? data.info : null;
        if (!detail) return;
        if (detail.playerState === 1 || detail.playerState === 3) info.started = true;
        if ('playerState' in detail && detail.playerState in states) {
          info.paused = detail.playerState !== 1;
          report.state(states[detail.playerState]);
        }
        if ('currentTime' in detail || 'duration' in detail) {
          if (Number.isFinite(detail.duration)) info.duration = detail.duration;
          report.time(detail.currentTime ?? 0, info.duration);
        }
      };
      addEventListener('message', listen);
      // Ask the embed to report, until it confirms it is listening.
      let tries = 0;
      const hello = setInterval(() => {
        if (info.ready || ++tries > 40 || !alive()) return clearInterval(hello);
        frame.contentWindow?.postMessage(JSON.stringify({event: 'listening', id: 1, channel: 'widget'}), YOUTUBE);
      }, 250);
      return {
        get paused() { return info.paused; },
        get duration() { return info.duration; },
        play: () => send('playVideo'),
        pause: () => send('pauseVideo'),
        seek: t => send('seekTo', [t, true]),
        stop() { clearInterval(hello); clearTimeout(blocked); clearTimeout(silent); removeEventListener('message', listen); frame.remove(); },
      };
    };
    const missing = {
      missing: 'No preview is available for this track.',
      failed: 'The preview could not be fetched.',
      paused: 'Lookups are paused for now.',
      full: 'The queue is full. Try again shortly.',
      slow: 'The lookup is taking too long. Try again.',
    };
    // Play the Deezer preview, or explain why there is none.
    async function clip(track, token, note) {
      const alive = () => token === request;
      if (!track.preview) {
        if (queue && !queue.stopped) return playAt(queue.index + 1);
        return fail(queue?.stopped ? 'YouTube lookups are paused. The list stops here.' : 'No YouTube match or preview for this track.');
      }
      status(note || 'Loading the preview…');
      source(track, 'Deezer preview');
      bar.querySelector('.player-alt').hidden = true;
      const data = await lookup(track.preview, 'preview', alive);
      if (!data) return;
      if (data.state !== 'ready' || !data.url) {
        if (queue && !queue.stopped) return playAt(queue.index + 1);
        return fail(missing[data.state] || missing.missing);
      }
      const slot = {};
      slot.media = media = fromAudio(data.url, () => alive() && media === slot.media);
      media.play();
      paint();
    }
    // Play one track: its YouTube match when there is one, else its preview.
    async function play(track, token, found) {
      const alive = () => token === request;
      show(track);
      mark('loading');
      paint();
      if (!found && track.youtube) {
        status('Finding the song on YouTube…');
        source(track, 'YouTube');
      }
      found ??= await match(track, alive);
      if (!found || !alive()) return;
      if (found.state === 'paused' && queue) queue.stopped = true;
      if (!found.video) return clip(track, token, track.youtube && 'No YouTube match. Loading the 30-second preview…');
      // A channel named after the artist adds nothing.
      const channel = found.channel && found.channel.toLowerCase() !== (track.artist || '').toLowerCase() ? found.channel : '';
      source(track, ['YouTube', channel].filter(Boolean).join(' · '));
      const watch = bar.querySelector('.player-watch');
      watch.href = 'https://www.youtube.com/watch?v=' + found.video;
      watch.hidden = false;
      const slot = {};
      const unplayable = () => {
        if (!alive()) return;
        halt();
        const watch = bar.querySelector('.player-watch');
        watch.href = 'https://www.youtube.com/watch?v=' + found.video;
        watch.hidden = false;
        mark('loading');
        clip(track, token, 'YouTube cannot play this video here. Loading the preview…')
          .catch(() => alive() && fail('The preview could not be loaded.'));
      };
      slot.media = media = fromYouTube(found.video, () => alive() && media === slot.media, unplayable);
      bar.querySelector('.player-alt').hidden = !track.preview;
      status('Starting YouTube…');
      paint();
    }
    // Keep up to three playable video IDs resolved ahead of the current track,
    // one lookup at a time. Closing the list or a quota pause stops it, and a
    // failing or full server stops it for now without walking the whole list.
    async function prefetch(q) {
      if (q.busy) return;
      q.busy = true;
      const alive = () => q === queue && !q.stopped;
      try {
        while (alive()) {
          let ready = 0, next = -1;
          for (let i = q.index + 1; i < q.tracks.length; i++) {
            if (q.found[i] === undefined) { next = i; break; }
            if (q.found[i].video && ++ready >= 3) break;
          }
          if (next < 0 || ready >= 3) break;
          const found = await match(q.tracks[next], alive);
          if (!found || found.state === 'failed' || found.state === 'full' || found.state === 'slow') break;
          q.found[next] = found;
          if (found.state === 'paused') q.stopped = true;
        }
      } catch {
        // A failed lookup leaves the rest to be resolved when it is reached.
      } finally {
        q.busy = false;
      }
    }
    async function playAt(i) {
      const q = queue;
      if (!q) return;
      if (i >= q.tracks.length) {
        halt();
        status('That was the last track.');
        paint();
        return;
      }
      q.index = Math.max(0, i);
      const track = q.tracks[q.index];
      const token = ++request;
      halt();
      pressed = track.youtube ? document.querySelector(':is(.track-preview,.song-play)[data-youtube="' + CSS.escape(track.youtube) + '"]') : null;
      try {
        // After a quota pause, only tracks already matched skip the preview.
        await play(track, token, q.found[q.index] ?? (q.stopped ? {state: 'paused'} : undefined));
      } catch {
        if (token === request) fail('Could not reach the catalogue. Try again.');
      }
      if (token === request && media) prefetch(q);
    }
    async function list(button) {
      close();
      const token = ++request;
      show({title: button.dataset.title || 'Loading the list…'});
      bar.querySelector('.player-info small').textContent = '';
      status('Loading the list…');
      try {
        const response = await fetch(button.dataset.queue, {
          method: 'POST', mode: 'same-origin', referrerPolicy: 'same-origin',
          headers: {'X-Heya-Local': 'queue'}, signal: AbortSignal.timeout(10000),
        });
        if (token !== request) return;
        if (!response.ok) throw new Error();
        const data = await response.json();
        const tracks = (data.tracks || []).filter(t => t && (t.youtube || t.preview));
        if (token !== request) return;
        if (!tracks.length) return fail('Nothing in this list can be played.');
        queue = {tracks, index: 0, found: [], stopped: false, busy: false};
        playAt(0);
      } catch {
        if (token === request) fail('Could not load the list. Try again.');
      }
    }
    async function single(button) {
      // The same track toggles.
      if (pressed === button && media) {
        media.paused ? media.play() : media.pause();
        return;
      }
      // A track in the playing list jumps within it. Anything else replaces it.
      const at = queue && button.dataset.youtube ? queue.tracks.findIndex(t => t.youtube === button.dataset.youtube) : -1;
      if (at >= 0) return playAt(at);
      if (queue) queue.stopped = true;
      queue = null;
      const token = ++request;
      halt();
      pressed = button;
      const {title, artist, youtube, preview, artistHref} = button.dataset;
      const href = button.dataset.href || button.closest('li')?.querySelector('a.song')?.href;
      try {
        await play({title, artist, youtube, preview, href, artistHref}, token);
      } catch {
        if (token === request) fail('Could not reach the catalogue. Try again.');
      }
    }
    document.addEventListener('click', event => {
      const target = event.target.closest('[data-queue], :is(.track-preview,.song-play):is([data-preview],[data-youtube])');
      if (!target) return;
      event.preventDefault();
      target.matches('[data-queue]') ? list(target) : single(target);
    });

    // While the player is open, links and search forms swap the page in place
    // instead of loading a new one, so the music carries on. History entries
    // made that way are swapped back the same way, as are details that arrive
    // for the open page. Only pages built on this layout can be swapped in;
    // anything else loads normally.
    let page = new AbortController(), travel = null;
    let shown = location.pathname + location.search;
    const soft = () => !!bar && !bar.hidden;
    // New details are swapped into the page in place, keeping the scroll position.
    function refresh(completedLookup) {
      go(location.pathname + location.search, {mode: 'replace', scroll: scrollY, fresh: true, completedLookup});
    }
    async function go(url, {mode = 'push', scroll = 0, fresh = false, completedLookup, recordRevision} = {}) {
      travel?.abort();
      const trip = travel = new AbortController();
      const target = new URL(url, location.href);
      let doc;
      try {
        // New details must not come back from the browser's copy of the page.
        const address = new URL(target);
        // A proxy may still have the older, previously settled revision.
        if (recordRevision) address.searchParams.set('_revision', recordRevision);
        const response = await fetch(address, {signal: trip.signal, headers: {Accept: 'text/html'},
          cache: fresh ? 'no-cache' : 'default'});
        if (!(response.headers.get('content-type') || '').startsWith('text/html')) throw new Error();
        doc = new DOMParser().parseFromString(await response.text(), 'text/html');
        if (!doc.querySelector('main#content')) throw new Error();
        // Keep where a redirect led, and the fragment that was asked for.
        const hash = target.hash;
        target.href = response.url;
        if (recordRevision) target.searchParams.delete('_revision');
        target.hash = hash;
      } catch {
        if (trip !== travel) return;
        travel = null;
        if (mode === 'pop') location.reload();
        else if (mode === 'replace') location.replace(target);
        else location.assign(target);
        return;
      }
      if (trip !== travel) return;
      travel = null;
      history.scrollRestoration = 'manual';
      if (mode === 'push') history.replaceState({...history.state, scroll: scrollY}, '');
      if (mode !== 'pop') history[mode === 'push' ? 'pushState' : 'replaceState']({soft: true}, '', target);
      history.scrollRestoration = 'manual';
      const swap = () => {
        page.abort();
        page = new AbortController();
        document.title = doc.title;
        root.classList.remove('awaiting');
        awaiting();
        for (const node of [...document.body.childNodes]) if (node !== bar) node.remove();
        document.body.prepend(...doc.body.childNodes);
        shown = location.pathname + location.search;
        setup(page.signal, completedLookup, recordRevision);
        relink();
        const anchor = mode === 'push' && target.hash && document.getElementById(decodeURIComponent(target.hash.slice(1)));
        if (anchor) anchor.scrollIntoView();
        else scrollTo(0, mode === 'push' ? 0 : scroll);
        const main = document.getElementById('content');
        if (main) {
          main.tabIndex = -1;
          main.focus({preventScroll: true});
        }
      };
      if (document.startViewTransition && !matchMedia('(prefers-reduced-motion: reduce)').matches) {
        document.startViewTransition(swap);
      } else {
        swap();
      }
    }
    document.addEventListener('click', event => {
      const a = event.target.closest('a[href]');
      if (!a || !soft() || event.defaultPrevented || event.button || event.metaKey || event.ctrlKey ||
          event.shiftKey || event.altKey || (a.target && a.target !== '_self') || a.hasAttribute('download') ||
          a.origin !== location.origin) return;
      // A jump within this page stays a jump.
      if (a.pathname === location.pathname && a.search === location.search && a.hash) return;
      event.preventDefault();
      go(a.href);
    });
    document.addEventListener('submit', event => {
      const form = event.target;
      if (!soft() || event.defaultPrevented || form.method !== 'get' || (form.target && form.target !== '_self')) return;
      const url = new URL(form.action, location.href);
      if (url.origin !== location.origin) return;
      event.preventDefault();
      url.search = new URLSearchParams(new FormData(form, event.submitter || undefined));
      go(url);
    });
    document.addEventListener('click', async event => {
      const button = event.target.closest('[data-share]');
      if (!button) return;
      const label = button.querySelector('.label');
      const say = text => {
        if (!label) return;
        label.textContent = text;
        button.setAttribute('aria-label', text);
        button.classList.add('said');
        clearTimeout(button.reset);
        button.reset = setTimeout(() => {
          label.textContent = 'Share';
          button.setAttribute('aria-label', 'Share');
          button.classList.remove('said');
        }, 2000);
      };
      try {
        if (navigator.share && matchMedia('(pointer: coarse)').matches) {
          await navigator.share({title: button.dataset.shareTitle || document.title, url: button.dataset.share});
        } else {
          await navigator.clipboard.writeText(button.dataset.share);
          say('Link copied');
        }
      } catch (error) {
        if (error.name !== 'AbortError') say('Copy failed');
      }
    });
    // A command on the download page.
    document.addEventListener('click', async event => {
      const button = event.target.closest('[data-copy]');
      if (!button) return;
      const pre = button.parentElement.querySelector('pre');
      const label = button.querySelector('span');
      try {
        await navigator.clipboard.writeText(pre.textContent);
        label.textContent = 'Copied';
      } catch {
        document.getSelection().selectAllChildren(pre);
        label.textContent = 'Text selected';
      }
      clearTimeout(button.reset);
      button.reset = setTimeout(() => { label.textContent = 'Copy'; }, 2000);
    });
    addEventListener('popstate', event => {
      // Only a change of page is swapped. A fragment change is the browser's.
      if (location.pathname + location.search === shown) return;
      go(location.href, {mode: 'pop', scroll: event.state?.scroll ?? 0});
    });
    setup(page.signal);

    const copy = $('.copy');
    if (copy) copy.onclick = async () => {
      try {
        await navigator.clipboard.writeText($('pre').textContent);
        copy.querySelector('span').textContent = 'Copied';
      } catch {
        const range = document.createRange();
        range.selectNodeContents($('pre'));
        document.getSelection().removeAllRanges();
        document.getSelection().addRange(range);
        copy.querySelector('span').textContent = 'Text selected';
      }
      setTimeout(() => { copy.querySelector('span').textContent = 'Copy JSON'; },2000);
    };
  });
})();

// Video links retain their normal destination for modified clicks and no JS.
(() => {
  let modal;
  const dismiss = () => modal?.close();
  window.addEventListener('pagehide', dismiss);
  window.addEventListener('popstate', dismiss);
  document.addEventListener('click', event => {
    const link = event.target.closest('a[data-video-id]');
    if (!link || event.defaultPrevented || event.button || event.altKey || event.shiftKey ||
        event.ctrlKey || event.metaKey || !/^[\w-]{11}$/.test(link.dataset.videoId)) return;
    event.preventDefault();
    document.dispatchEvent(new Event('heya:player-stop'));
    dismiss();
    const dialog = modal = document.createElement('dialog');
    dialog.className = 'video-modal';
    dialog.setAttribute('aria-labelledby', 'video-title');
    dialog.innerHTML = '<header><h2 id="video-title"></h2><button autofocus type="button" aria-label="Close video">' +
      '<svg class="icon" aria-hidden="true"><use href="/icons.svg#close"/></svg></button></header>' +
      '<div class="video-stage"></div><footer><span>YouTube</span><a target="_blank" rel="noopener noreferrer">' +
      'Open on YouTube <svg class="icon" aria-hidden="true"><use href="/icons.svg#launch"/></svg></a></footer>';
    dialog.querySelector('h2').textContent = link.dataset.videoTitle || 'Video';
    dialog.querySelector('a').href = 'https://www.youtube.com/watch?v=' + link.dataset.videoId;
    const frame = document.createElement('iframe');
    frame.title = dialog.querySelector('h2').textContent;
    frame.allow = 'autoplay; encrypted-media; fullscreen; picture-in-picture';
    frame.allowFullscreen = true;
    frame.referrerPolicy = 'strict-origin-when-cross-origin';
    frame.src = 'https://www.youtube-nocookie.com/embed/' + link.dataset.videoId + '?autoplay=1&playsinline=1&rel=0';
    dialog.querySelector('.video-stage').append(frame);
    dialog.querySelector('button').onclick = () => dialog.close();
    dialog.addEventListener('click', e => { if (e.target === dialog) dialog.close(); });
    dialog.addEventListener('close', () => {
      dialog.remove();
      if (modal === dialog) modal = null;
    }, {once: true});
    document.body.append(dialog);
    dialog.showModal();
  }, true);
})();
