// The page's side of the console's frame contract: it says it's ready, takes the theme, reports
// its height and where it is. In a browser of its own it goes by the browser's theme.
const shell = window.parent;
let origin = null;
function send(msg) {
  if (origin) shell.postMessage({ starmole: 1, ...msg }, origin);
}
function size() {
  send({ type: 'size', height: document.documentElement.scrollHeight });
}
function theme(name) {
  document.body.classList.toggle('dark', name === 'dark');
  size();
}
if (shell === window) {
  const dark = matchMedia('(prefers-color-scheme: dark)');
  const follow = () => theme(dark.matches ? 'dark' : 'light');
  dark.addEventListener('change', follow);
  follow();
} else {
  addEventListener('message', (e) => {
    if (e.source !== shell || !e.data || e.data.starmole !== 1) return;
    if (e.data.type === 'init') {
      origin = e.origin;
      theme(e.data.context.theme);
      send({ type: 'navigate', path: location.pathname + location.search });
    } else if (e.data.type === 'theme' && e.origin === origin) {
      theme(e.data.theme);
    }
  });
  new ResizeObserver(size).observe(document.body);
  shell.postMessage({ starmole: 1, type: 'ready' }, '*');
}

// Asks for the page again every 15 seconds. It stays as it was when that fails, or when someone
// is selecting text in it or has the keyboard on a link.
const main = document.querySelector('main');
setInterval(async () => {
  // Added as text: URLSearchParams would write the spaces in a tag as `+`, which stays one.
  const again = location.pathname + (location.search ? `${location.search}&part` : '?part');
  const response = await fetch(again, { cache: 'no-store' }).catch(() => null);
  const text = response?.ok ? await response.text() : null;
  const busy = !getSelection().isCollapsed || main.contains(document.activeElement);
  if (text !== null && !busy) main.innerHTML = text;
}, 15000);
