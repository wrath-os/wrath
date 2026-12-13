// The page's side of the console's frame contract: it says it's ready, takes the theme and
// reports its height.
const shell = window.parent;
let origin = null;
function send(msg) {
  if (origin) shell.postMessage({ starmole: 1, ...msg }, origin);
}
addEventListener('message', (e) => {
  if (e.source !== shell || !e.data || e.data.starmole !== 1) return;
  if (e.data.type === 'init') origin = e.origin;
  else if (e.data.type !== 'theme' || e.origin !== origin) return;
  const theme = e.data.type === 'init' ? e.data.context.theme : e.data.theme;
  document.body.classList.toggle('dark', theme === 'dark');
  size();
});
function size() {
  send({ type: 'size', height: document.documentElement.scrollHeight });
}
new ResizeObserver(size).observe(document.body);
shell.postMessage({ starmole: 1, type: 'ready' }, '*');

const sleep = (ms) => new Promise((done) => setTimeout(done, ms));

// Asks again for what runs every 15 seconds and for the plan every minute, which mostly comes from
// its cache. A piece the page doesn't have isn't asked for, a failed ask leaves the piece as it
// was, and nothing moves while a button waits to be pressed again or something runs.
let armed = null;
let acting = false;
async function into(id) {
  const piece = document.getElementById(id);
  if (!piece) return;
  const response = await fetch(id, { cache: 'no-store' }).catch(() => null);
  const text = response?.ok ? await response.text() : null;
  if (text !== null && !armed && !acting) piece.innerHTML = text;
}
into('plan');
setInterval(() => into('now'), 15000);
setInterval(() => into('plan'), 60000);

// Sends the agent one request and shows what it says back, in its own lines. Returns how it
// ended, null when the stream was lost first, or undefined when nothing answered.
async function ask(request, log) {
  const body = JSON.stringify(request);
  const headers = { 'x-wrath': '1' };
  const response = await fetch('do', { method: 'POST', headers, body }).catch(() => null);
  if (!response || response.status >= 500) return undefined;
  if (!response.ok) return { exit: 1, error: await response.text() };
  log.textContent = '';
  const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
  for (let rest = ''; ; ) {
    const { done, value } = await reader.read().catch(() => ({ done: true }));
    if (done) return null;
    const lines = (rest + value).split('\n');
    rest = lines.pop();
    for (const text of lines) {
      const line = JSON.parse(text);
      if ('exit' in line) return line;
      const said = line.out ?? line.err;
      if (said !== undefined) log.append(said + '\n');
    }
  }
}

// A switch can restart starmole, which loses the stream but not the switch: asking again with the
// same id follows the one that runs. A reboot isn't asked for twice.
async function act(request) {
  const log = document.getElementById('log');
  const reboot = request.verb === 'reboot';
  const disable = (disabled) => {
    acting = disabled;
    for (const button of document.querySelectorAll('button')) button.disabled = disabled;
  };
  log.hidden = false;
  log.textContent = '';
  request.id = crypto.randomUUID();
  disable(true);
  try {
    let ended = await ask(request, log);
    for (let tries = 0; !ended && !reboot && tries < 90; tries++) {
      await sleep(2000);
      ended = await ask(request, log);
    }
    if (ended?.error) log.append(ended.error);
    else if (ended?.exit) log.append(`It failed (${ended.exit}).`);
    else if (reboot && ended !== undefined) log.append('Rebooting.');
    else log.append(ended ? 'Done.' : "Couldn't reach the machine.");
  } finally {
    disable(false);
  }
  into('now');
  into('plan');
}

// What changes the machine takes a second press.
function disarm() {
  if (!armed) return;
  clearTimeout(armed.timer);
  armed.button.textContent = armed.label;
  armed = null;
}
addEventListener('click', (e) => {
  const button = e.target.closest('button');
  const again = button && armed?.button === button;
  disarm();
  if (again) {
    act(JSON.parse(button.dataset.ask));
  } else if (button) {
    armed = { button, label: button.textContent, timer: setTimeout(disarm, 4000) };
    button.textContent = 'Press again to do it';
  }
});
