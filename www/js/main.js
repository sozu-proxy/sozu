// The garden: puts the picture, the walk, the places and the page together.
import { Garden, V, clamp, ease, lerp, setFog } from './kit.js';
import { h, rich } from './dom.js';
import { LINES, PLACES, buildLand } from './places/land.js';
import { Arcade } from './places/arcade.js';
import { Gate } from './places/gate.js';
import { Hill } from './places/hill.js';
import { Lanterns } from './places/lanterns.js';
import { Moon } from './places/moon.js';
import { River } from './places/river.js';
import { Pavilion } from './places/pavilion.js';
import { Rules } from './places/rules.js';
import { Quay } from './places/quay.js';
import { Stone } from './places/stone.js';
import { Workshop } from './places/workshop.js';
import { Tomorrow } from './places/tomorrow.js';
import { Waters } from './places/waters.js';
import * as sozu from './sozu.js';
import { Sound } from './sound.js';
import { closeFlat, flatPage, otherLanguage } from './flat.js';
import { Ui } from './ui.js';
import { View } from './view.js';
import { Paths, Visitor } from './walk.js';
import { ROUTE } from './route.js';
import { language, pickLanguage, switchLanguage, t } from './text.js';

const $ = id => document.getElementById(id);
const query = new URLSearchParams(location.search);
const still = matchMedia('(prefers-reduced-motion: reduce)').matches;

/** From the sky, for the map: higher on a phone, where the panel takes half. */
const sky = tall => {
  const direction = V(0, -146, -55.2).normalize();
  return { position: V(0, 0, lerp(-9, -15, tall)).addScaledVector(direction, -lerp(156, 192, tall)), direction, fov: 50 };
};

let inventory = [];
/** What Sōzu does in a place. From the hill, one sees everything. */
const features = id => (id === 'hill' ? inventory : inventory.filter(f => f.p === id));

/** The state that the places share, and what they can ask for. */
const world = {
  request: { method: 'GET', hostname: 'example.com', path: '/api/orders', headers: [] },
  route: { ...ROUTE }, // what the gates of the walk do
  cluster: 'garden', // the one that the rules chose
  answer: null, // the last answer to the request: {status, cluster, backend}
  sound: new Sound(),
  place: PLACES[0],
  places: {},
  features,
  discovered: new Set(), // the features that the visitor has read
  still,
  map: false,
  moving: false,
  busy: false, // a place moves the camera: the signs would be in the way

  get tall() {
    return view.tall;
  },
  discover(list) {
    for (const f of list) world.discovered.add(f);
  },
  setRequest(request) {
    Object.assign(world, { request, cluster: 'garden', answer: null });
    ui.top();
  },
  setSound(on) {
    world.sound.set(on);
    ui.top();
  },
  switchLanguage() {
    switchLanguage();
    if (flat()) openFlat();
    else speak();
  },
  showMap(on) {
    world.map = on;
    if (on) world.sound.play('rise');
    ui.top();
    ui.panel();
  },
  /** Walk to a place, or stand there at once where motion is reduced. */
  visit(place, done) {
    world.map = false;
    ui.folded = false;
    const arrive = () => {
      world.moving = false;
      ui.panel();
      world.places[place.id]?.enter?.();
      if (world.places[place.id]) world.sound.play('drop');
      done?.();
    };
    ui.top();
    if (world.place && world.place !== place) world.places[world.place.id]?.leave?.();
    const here = world.place === place && !world.moving;
    world.place = place;
    history.replaceState(null, '', `#${place.id}`);
    const stop = stopOf(place);
    if (still) visitor.stand(stop);
    if (still || here) {
      if (here && !still) visitor.go(stop);
      return arrive();
    }
    world.moving = true;
    ui.panel();
    visitor.go(stop, arrive);
  },
};

let ui = null;
let view = null;
let garden = null;
let visitor = null;
let paths = null;

const stopOf = place => (view.tall > 0.5 && place.tall) || place.stop;

/* ---------- the loop ---------- */

const pose = { sky: 0, clear: 0, own: 0, hero: 1, left: 0, bottom: 0, last: null };
let hero = null;
const heroAt = V(0, 0, 0);
let clock = 0;
let before = 0;

/** Between two poses. */
function mix(a, b, u) {
  if (u <= 0.001) return a;
  if (u >= 0.999) return b;
  return {
    position: a.position.clone().lerp(b.position, u),
    direction: a.direction.clone().lerp(b.direction, u).normalize(),
    fov: lerp(a.fov ?? 50, b.fov ?? 50, u),
  };
}

function update(dt) {
  clock += dt;
  const wasWalking = visitor.speed > 0.05;
  visitor.update(dt);
  const place = world.place && world.places[world.place.id];
  for (const p of Object.values(world.places)) p.update(clock, dt);

  // Walking freely, the visitor leaves a place, then comes into another.
  if (wasWalking && !world.moving) {
    const near = PLACES.find(p => Math.hypot(stopOf(p).at[0] - visitor.at.x, stopOf(p).at[1] - visitor.at.z) < 3.4) ?? null;
    if (near !== world.place) {
      place?.leave?.();
      world.place = near;
      if (near) history.replaceState(null, '', `#${near.id}`);
      ui.panel();
      world.places[near?.id]?.enter?.();
    }
  }

  // The camera is the eyes of the visitor, unless a place or the map takes it.
  const own = !world.moving && place?.pose?.();
  if (own) pose.last = own;
  world.busy = !!own;
  pose.own = still ? +!!own : ease(pose.own, own ? 1 : 0, dt, 0.4);
  pose.sky = still ? +world.map : ease(pose.sky, world.map ? 1 : 0, dt, 0.45);
  pose.left = ease(pose.left, ui.covered.left, dt, 0.2);
  pose.bottom = ease(pose.bottom, ui.covered.bottom, dt, 0.2);
  let eye = { position: visitor.at, direction: visitor.direction, fov: 50 };
  if (pose.last) eye = mix(eye, pose.last, pose.own);
  eye = mix(eye, sky(view.tall), pose.sky);
  // Seen from high above, the air is clear.
  pose.clear = still ? +!!own?.clear : ease(pose.clear, own?.clear ? 1 : 0, dt, 0.45);
  const above = Math.max(pose.sky, pose.clear);
  setFog(lerp(0.62, 0.16, above));
  garden.sand.uniforms.amp.value = garden.sand.uniforms.pulse.value = 1 - 0.7 * above;
  view.aim(eye, pose);

  // The request goes ahead of the visitor, unless a place leads it.
  const led = place?.lead?.();
  if (!led) {
    const d = visitor.direction.setY(0).normalize();
    const target = V(
      visitor.at.x + d.x * 7 - d.z * 0.9,
      visitor.at.y - 1.35 + 0.12 * Math.sin(clock * 1.7),
      visitor.at.z + d.z * 7 + d.x * 0.9,
    );
    if (heroAt.distanceTo(target) > 30) heroAt.copy(target);
    heroAt.lerp(target, 1 - Math.exp(-dt / 0.28));
  } else heroAt.copy(led);
  // Where a place shows something else, it steps aside.
  pose.hero = ease(pose.hero, own && !led ? 0 : 1, dt, 0.2);
  const life = led ? (place.life ?? 1) : 1;
  hero.go(heroAt, clock, pose.hero * (1 - pose.sky) * life, led ? 0.16 : 0.13);

  garden.tick(clock, view.camera);
}

function frame(now) {
  requestAnimationFrame(frame);
  const passed = (now - before) / 1000;
  before = now;
  if (flat()) return;
  if (document.body.classList.contains('entered')) view.watch(passed);
  update(Math.min(passed, 0.1));
  view.draw(garden, clock);
  ui.drawSigns(view);
  ui.drawLabels(garden, view);
  measure();
}

/** `?mesure` writes what a picture costs. */
const gauge = query.has('mesure') && h('div', { id: 'measure' });
function measure() {
  if (!gauge) return;
  const { calls, triangles } = view.renderer.info.render;
  gauge.textContent = `${Math.round(view.fps ?? 0)} i/s  ${calls} calls  ${Math.round(triangles / 1000)}k tri  q${view.level}`;
}

/* ---------- hands and keys ---------- */

function listen(canvas) {
  let held = null;
  canvas.addEventListener('pointerdown', e => {
    if (held) return;
    canvas.setPointerCapture(e.pointerId);
    held = { id: e.pointerId, x: e.clientX, y: e.clientY, far: 0, at: performance.now() };
    canvas.classList.add('held');
  });
  canvas.addEventListener('pointermove', e => {
    if (held?.id !== e.pointerId) return;
    const [dx, dy] = [e.clientX - held.x, e.clientY - held.y];
    held.far += Math.abs(dx) + Math.abs(dy);
    [held.x, held.y] = [e.clientX, e.clientY];
    if (held.far > 8 && !world.map) visitor.turn(dx * 0.0042, dy * 0.0036);
  });
  const release = e => {
    if (held?.id !== e.pointerId) return;
    canvas.classList.remove('held');
    if (e.type === 'pointerup' && held.far <= 8 && performance.now() - held.at < 600) walkTo(e.clientX, e.clientY);
    held = null;
  };
  canvas.addEventListener('pointerup', release);
  canvas.addEventListener('pointercancel', release);

  const down = new Set();
  const typing = () => document.activeElement?.matches('input, select, textarea') || document.querySelector('dialog[open]');
  const steer = () => {
    const has = (...codes) => codes.some(c => down.has(c));
    visitor.keys.ahead = has('ArrowUp', 'KeyW') - has('ArrowDown', 'KeyS');
    visitor.keys.side = has('KeyD') - has('KeyA');
    visitor.keys.turn = has('ArrowRight') - has('ArrowLeft');
    if ((visitor.keys.ahead || visitor.keys.side) && world.moving) {
      world.moving = false;
      world.place = null;
      ui.panel();
    }
  };
  addEventListener('keydown', e => {
    if (e.ctrlKey || e.metaKey || e.altKey || typing() || !document.body.classList.contains('entered')) return;
    if (e.key === 'm' || e.key === 'M') return void world.showMap(!world.map);
    if (e.key === 'Escape' && world.map) return void world.showMap(false);
    if (!/^(Arrow(Up|Down|Left|Right)|Key[WASD])$/.test(e.code) || world.map) return;
    if (e.code.startsWith('Arrow') && document.activeElement?.closest('#panel')) return; // the panel scrolls
    e.preventDefault();
    down.add(e.code);
    steer();
  });
  addEventListener('keyup', e => {
    down.delete(e.code);
    steer();
  });
  addEventListener('blur', () => {
    down.clear();
    steer();
  });
}

/** The picture was touched: act on what is there, or walk to it. */
function walkTo(x, y) {
  const { camera, width, height } = view;
  const far = V((x / width) * 2 - 1, 1 - (y / height) * 2, 0.5)
    .applyMatrix4(camera.projectionMatrixInverse)
    .applyMatrix4(camera.matrixWorld);
  const ray = far.sub(camera.position);
  // What stands there answers first, then the ground.
  if (!world.map && !world.moving && world.places[world.place?.id]?.touch?.(camera.position, ray.clone().normalize())) return;
  if (ray.y >= -0.01) return;
  const spot = camera.position.clone().addScaledVector(ray, -camera.position.y / ray.y);
  if (world.map) {
    const near = p => Math.hypot(p.map[0] - spot.x, p.map[1] - spot.z);
    const place = PLACES.reduce((a, b) => (near(a) < near(b) ? a : b));
    if (near(place) < 12) world.visit(place);
    return;
  }
  const point = paths.nearest(spot.x, spot.z, 5);
  if (!point) return;
  const place = PLACES.find(p => Math.hypot(stopOf(p).at[0] - point.x, stopOf(p).at[1] - point.z) < 2.6);
  if (place) return world.visit(place);
  if (world.place) world.places[world.place.id]?.leave?.();
  world.place = null;
  const stop = { at: [point.x, point.z], y: 2.4 };
  if (still) {
    visitor.at.set(point.x, 2.4, point.z);
    return void ui.panel();
  }
  world.moving = true;
  ui.panel();
  visitor.go(stop, () => {
    world.moving = false;
    ui.panel();
  });
}

/* ---------- the start ---------- */

function welcome() {
  if (document.body.classList.contains('entered')) return;
  const enter = sound => {
    document.body.classList.add('entered');
    $('welcome').replaceChildren();
    if (sound) world.setSound(true);
    const place = PLACES.find(p => p.id === location.hash.slice(1)) ?? PLACES[0];
    world.visit(place);
  };
  $('welcome').replaceChildren(
    h('h1', {}, 'Sōzu'),
    h('p', {}, ...rich(t('welcome'))),
    h(
      'div',
      { class: 'row' },
      h('button', { class: 'go', type: 'button', onclick: () => enter(true) }, t('enterWithSound')),
      h('button', { class: 'line', type: 'button', onclick: () => enter(false) }, t('enter')),
    ),
    h(
      'div',
      { class: 'also' },
      otherLanguage(() => world.switchLanguage()),
      h('button', { type: 'button', onclick: openFlat }, t('flat.link')),
    ),
  );
}

/** Say everything again, in the language of the moment. */
function speak() {
  ui.render();
  welcome();
  for (const place of Object.values(world.places)) place.say?.();
}

/* ---------- the page of text ---------- */

/** Whether it hides the garden. */
const flat = () => document.documentElement.classList.contains('flat');

function openFlat() {
  // The garden waits behind, unless it was not drawn: the address asked for the
  // text, or this browser cannot show it.
  const back = ui && (() => (closeFlat(), speak()));
  flatPage({ features, back, asked: query.has('flat'), switchLanguage: world.switchLanguage });
}

async function start() {
  pickLanguage();
  const loaded = fetch('data/inventory.json')
    .then(r => r.json())
    .then(list => (inventory = list))
    .catch(() => {}); // The garden works without its descriptions.
  try {
    if (query.has('flat')) throw new Error('asked');
    view = new View($('garden'), { quality: query.has('q') ? +query.get('q') : undefined });
  } catch {
    await loaded;
    return openFlat();
  }
  // The words of the garden are drawn with these fonts, and Sōzu runs in it.
  const fonts = ['400 20px Shizuku', '500 20px Shizuku', '500 20px Kode'].map(f => document.fonts.load(f, 'aō'));
  await Promise.all([Promise.all(fonts).catch(() => {}), sozu.load()]);

  garden = new Garden();
  paths = new Paths(LINES);
  visitor = new Visitor(
    paths,
    PLACES.flatMap(p => [p.stop, p.tall])
      .filter(Boolean)
      .map(s => ({ x: s.at[0], z: s.at[1] })),
  );
  visitor.still = still;
  buildLand(garden);
  ui = new Ui(world);
  for (const [id, Place] of Object.entries({
    gate: Gate,
    river: River,
    rules: Rules,
    arcade: Arcade,
    lanterns: Lanterns,
    waters: Waters,
    quay: Quay,
    stone: Stone,
    workshop: Workshop,
    tomorrow: Tomorrow,
    hill: Hill,
    pavilion: Pavilion,
    moon: Moon,
  }))
    world.places[id] = new Place(garden.zone(id), world, ui);
  hero = garden.hero();
  document.body.append(...(gauge ? [gauge] : []));

  const resize = () => view.size(innerWidth, innerHeight);
  addEventListener('resize', resize);
  resize();
  const first = PLACES.find(p => p.id === location.hash.slice(1)) ?? PLACES[0];
  visitor.stand(first === PLACES[0] ? { at: [-1.2, 43], y: 3.2, look: [-1.1, 2.4, 26] } : stopOf(first));
  world.place = first;
  ui.render();
  welcome();
  listen($('garden'));
  addEventListener('hashchange', () => {
    const place = PLACES.find(p => p.id === location.hash.slice(1));
    if (place && place !== world.place && !flat()) world.visit(place);
  });
  requestAnimationFrame(now => {
    before = now;
    requestAnimationFrame(frame);
  });
  loaded.then(() => ui.panel());
}

// The tests drive the garden one step at a time.
globalThis.garden = {
  world,
  step: (dt, n = 1) => {
    for (let i = 0; i < n; i++) update(dt);
  },
  get view() {
    return view;
  },
  get garden() {
    return garden;
  },
  get visitor() {
    return visitor;
  },
  clamp,
};
start();
