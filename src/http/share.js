// The play button of a shared song. Without this script it is a link to YouTube.
// Nothing of YouTube is loaded before somebody presses it.
(() => {
  const YOUTUBE = 'https://www.youtube-nocookie.com';
  const button = document.querySelector('.play');
  if (!button) return;
  const card = document.querySelector('.card');
  const art = document.querySelector('.art');
  const said = document.querySelector('.said');
  const offer = video => {
    button.dataset.video = video;
    button.href = 'https://www.youtube.com/watch?v=' + video;
    button.hidden = false;
  };

  const play = () => {
    const video = button.dataset.video;
    const frame = document.createElement('iframe');
    frame.title = 'Video on YouTube';
    frame.allow = 'autoplay; encrypted-media; fullscreen; picture-in-picture';
    frame.referrerPolicy = 'strict-origin-when-cross-origin';
    frame.src = YOUTUBE + '/embed/' + video + '?enablejsapi=1&autoplay=1&playsinline=1&rel=0&origin=' + encodeURIComponent(location.origin);
    let ready = false, tries = 0;
    // A video that may not play here stays a link.
    const refused = () => {
      stop();
      frame.remove();
      card.classList.remove('playing');
      button.hidden = false;
      button.dataset.away = '';
      said.textContent = 'This video only plays on YouTube. Press again to open it there.';
      button.focus();
    };
    const listen = event => {
      if (event.origin !== YOUTUBE || event.source !== frame.contentWindow) return;
      let data;
      try { data = JSON.parse(event.data); } catch { return; }
      if (data.event === 'onReady') ready = true;
      if (data.event === 'onError') refused();
    };
    let loaded = false;
    frame.onload = () => { loaded = true; };
    const hello = setInterval(() => {
      if (!loaded) return;
      if (ready || ++tries > 40) return clearInterval(hello);
      frame.contentWindow?.postMessage(JSON.stringify({event: 'listening', id: 1, channel: 'widget'}), YOUTUBE);
    }, 250);
    const stop = () => { clearInterval(hello); removeEventListener('message', listen); };
    addEventListener('message', listen);
    said.textContent = '';
    button.hidden = true;
    card.classList.add('playing');
    art.append(frame);
    frame.focus();
  };

  button.addEventListener('click', event => {
    if (!button.dataset.video || 'away' in button.dataset || event.metaKey || event.ctrlKey || event.shiftKey) return;
    event.preventDefault();
    play();
  });

  // Not known yet: ask, and show the button once it is there.
  const find = async () => {
    said.textContent = 'Looking for the video…';
    // A search takes some seconds, and longer when others wait before it.
    for (let i = 0; i < 50; i++) {
      if (i) await new Promise(done => setTimeout(done, i < 15 ? 1000 : 3000));
      const answer = await fetch(button.dataset.find, {
        method: i ? 'GET' : 'POST', mode: 'same-origin', referrerPolicy: 'same-origin',
        headers: {'X-Heya-Local': 'youtube'}, signal: AbortSignal.timeout(10000),
      });
      if (!answer.ok) return;
      const data = await answer.json();
      if (data.state === 'ready' && /^[\w-]{11}$/.test(data.video || '')) return offer(data.video);
      if (data.state !== 'pending') return;
    }
  };
  if (button.dataset.find) find().catch(() => {}).then(() => { said.textContent = ''; });
})();
