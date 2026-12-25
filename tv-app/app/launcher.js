// FileList Cinema for LG webOS: finds the FileList Cinema server on the home network and opens its web UI
// (which already handles the TV remote). The server address is remembered; if it stops answering (the PC got a
// new IP), the local network is searched again. Press OK while connecting to type an address instead.
'use strict';

const KEY = 'flc.server';
const PORT = 3000;
const DEFAULT_SERVER = '192.168.1.147:3000'; // the PC's address when the app was made; found again by the search if it changes
const FALLBACK_SUBNETS = ['192.168.1', '192.168.0', '192.168.3', '10.0.0'];

const $ = (s) => document.querySelector(s);
const status = (text) => ($('#status').textContent = text);
let auto = true; // false once the user takes over (presses a key or the search finds nothing)

function load() {
  try { return localStorage.getItem(KEY); } catch { return null; }
}
function save(server) {
  try { localStorage.setItem(KEY, server); } catch { /* not persisted; the search finds it next time */ }
}

// "http://192.168.1.5:3000/" → "192.168.1.5:3000"; a bare host gets the default port
function normalize(input) {
  let s = String(input || '').trim().replace(/^https?:\/\//i, '').replace(/\/.*$/, '');
  if (!s) return '';
  if (!/:\d+$/.test(s)) s += ':' + PORT;
  return s;
}

// Is FileList Cinema at this address? Its /icon.png is a 256×256 PNG; an image needs no CORS, and the TV's own
// services (which also listen on port 3000) don't serve one.
function probe(server, timeout = 2500) {
  return new Promise((resolve) => {
    const img = new Image();
    const done = (ok) => {
      clearTimeout(timer);
      img.onload = img.onerror = null;
      img.src = '';
      resolve(ok);
    };
    const timer = setTimeout(() => done(false), timeout);
    img.onload = () => done(img.naturalWidth === 256);
    img.onerror = () => done(false);
    img.src = `http://${server}/icon.png?probe=${Date.now()}`;
  });
}

function open(server) {
  save(server);
  status(`Opening ${server}…`);
  // ?app=webos tells the web UI it runs inside the app, so Back on its home screen exits the app
  location.replace(`http://${server}/?app=webos`);
}

// Probes every address in the given /24 subnets, a batch at a time; resolves with the first server found.
async function scan(subnets) {
  const hosts = [];
  for (const net of subnets) for (let i = 1; i < 255; i++) hosts.push(`${net}.${i}:${PORT}`);
  const batch = 64;
  for (let i = 0; i < hosts.length; i += batch) {
    status(`Searching the network… ${Math.round((i / hosts.length) * 100)}%`);
    const slice = hosts.slice(i, i + batch);
    const found = await new Promise((resolve) => {
      let pending = slice.length;
      for (const h of slice) {
        probe(h, 1500).then((ok) => {
          if (ok) resolve(h);
          else if (--pending === 0) resolve(null);
        });
      }
    });
    if (found) return found;
  }
  return null;
}

function subnetsToSearch(known) {
  const nets = known.map((s) => s.split(':')[0].split('.').slice(0, 3).join('.')).filter((n) => /^\d+\.\d+\.\d+$/.test(n));
  return [...new Set([...nets, ...FALLBACK_SUBNETS])];
}

function showForm(message) {
  auto = false;
  status(message);
  $('#hint').hidden = true;
  $('#form').hidden = false;
  const input = $('#server');
  if (!input.value) input.value = load() || DEFAULT_SERVER;
  $('#connect').focus();
}

async function connectTo(server) {
  status(`Connecting to ${server}…`);
  if (await probe(server)) return open(server);
  showForm(`FileList Cinema isn't answering at ${server}. Is FileListCinema.exe running, with HOST=0.0.0.0?`);
}

async function searchAndOpen(known) {
  const found = await scan(subnetsToSearch(known));
  if (found) return open(found);
  showForm('No FileList Cinema server found on the network. Type its address:');
}

async function start() {
  const saved = load();
  const candidates = [...new Set([saved, DEFAULT_SERVER].filter(Boolean))];
  for (const server of candidates) {
    if (!auto) return;
    status(`Connecting to ${server}…`);
    if (await probe(server)) {
      if (auto) open(server);
      return;
    }
  }
  if (!auto) return;
  const found = await scan(subnetsToSearch(candidates));
  if (!auto) return;
  if (found) return open(found);
  showForm('No FileList Cinema server found on the network. Type its address:');
}

$('#form').addEventListener('submit', (e) => {
  e.preventDefault();
  const server = normalize($('#server').value);
  if (server) connectTo(server);
});
$('#scan').addEventListener('click', () => {
  status('Searching the network…');
  searchAndOpen([normalize($('#server').value), load() || DEFAULT_SERVER]);
});

// Remote: OK/arrows during the automatic connect show the form; arrows move between the form's controls;
// Back leaves the app.
document.addEventListener('keydown', (e) => {
  if (e.keyCode === 461 || e.key === 'GoBack' || e.key === 'Escape') {
    e.preventDefault();
    window.close();
    return;
  }
  if (auto) {
    if (['Enter', 'ArrowUp', 'ArrowDown', 'ArrowLeft', 'ArrowRight'].includes(e.key)) {
      e.preventDefault();
      showForm('Type the server address, or search the network:');
    }
    return;
  }
  const input = $('#server');
  const order = { input, connect: $('#connect'), scan: $('#scan') };
  const at = document.activeElement;
  let next = null;
  if (e.key === 'ArrowDown' && at === input) next = order.connect;
  else if (e.key === 'ArrowUp' && at !== input) next = input;
  else if (e.key === 'ArrowRight' && at === order.connect) next = order.scan;
  else if (e.key === 'ArrowLeft' && at === order.scan) next = order.connect;
  else if (!['input', 'connect', 'scan'].some((k) => order[k] === at) && e.key.startsWith('Arrow')) next = order.connect;
  if (next) {
    e.preventDefault();
    next.focus();
  }
});

start();
