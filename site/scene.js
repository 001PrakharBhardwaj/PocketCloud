// The 3D cloud behind the page. One number drives it: `p`, the chapter the reader is in
// (0 closed cloud, 1 opened, 2 choosing a device, 3 night, 4 closed again).
import * as T from './vendor/three.module.min.js';

const $ = s => document.querySelector(s);
const still = matchMedia('(prefers-reduced-motion: reduce)').matches;
const stage = $('.stage'), canvas = $('#scene'), mark = $('.stage .mark'), night = $('.night');
const chapters = [...document.querySelectorAll('.chapter')], texts = chapters.map(c => c.firstElementChild);
const radios = [...document.querySelectorAll('input[name=home]')];
const narrow = matchMedia('(max-width:760px),(max-aspect-ratio:1/1)');
const clamp = (x, a = 0, b = 1) => Math.min(b, Math.max(a, x));
const mix = (a, b, t) => a + (b - a) * t;
const ease = (a, b, x) => { x = clamp((x - a) / (b - a)); return x * x * (3 - 2 * x); };

// Which device keeps the photo. Works without WebGL too.
let home = 2;
const asleep = [
  'beach.jpg is on the laptop, so it waits there. It stays in your library, and opens again when the laptop wakes.',
  'beach.jpg is on your phone, so it opens right there.',
  'beach.jpg is on your old phone, so your phone can still open it, straight from there.',
];
function keepOn(i) { home = i; radios[i].checked = true; $('#asleep').textContent = asleep[i]; }
radios.forEach((r, i) => r.addEventListener('change', () => keepOn(i)));
keepOn(Math.max(0, radios.findIndex(r => r.checked)));

// The storage slider among the setup steps.
const lend = $('#lend'), lent = () => {
  $('#lent').textContent = `${lend.value} GB`; $('#room').textContent = `Room for about ${(lend.value * 250).toLocaleString('en')} photos of 4 MB`;
  lend.style.setProperty('--at', `${(lend.value - lend.min) / (lend.max - lend.min) * 100}%`);
};
lend.addEventListener('input', lent); lent();

// The words move onto the stage, so they fade in place instead of sliding over the devices.
// (Without this script they stay in their chapters and scroll like any page.)
const words = document.createElement('div'); words.className = 'words'; stage.append(words);
texts.forEach((t, i) => {
  t.classList.add(...[...chapters[i].classList].filter(c => c !== 'chapter')); words.append(t);
  // Reached with the keyboard: scroll to the chapter it belongs to.
  t.addEventListener('focusin', () => { if (Math.abs(position() - i) > .3) scrollTo({ top: chapters[i].offsetTop + 2, behavior: 'instant' }); });
});

// The small menu shows between the first screen and the setup steps.
const float = $('.float');
function menu() {
  const on = scrollY > stage.offsetHeight && $('#start').getBoundingClientRect().top > innerHeight * .5;
  float.classList.toggle('show', on); float.inert = !on;
}
addEventListener('scroll', menu, { passive: true }); menu();

// Reading position: holds still for part of each chapter, then moves to the next.
function position() {
  const y = scrollY, vh = stage.offsetHeight;
  for (let i = 0; i < chapters.length - 1; i++) {
    const top = chapters[i].offsetTop, h = chapters[i].offsetHeight;
    if (y < top + h) return i + clamp(((y - top) / h - .3) / .7);
  }
  return chapters.length - 1;
}
function page(p) {
  texts.forEach((t, i) => {
    const d = p - i, o = clamp(1.45 - Math.abs(d) * (narrow.matches ? 5.4 : 3.4)); // on phones the words share the space the cloud passes through
    t.style.opacity = o; t.style.transform = `translateY(${-d * 70}px)`; t.classList.toggle('on', o > .5);
  });
  mark.style.opacity = clamp(1 - p * 1.8);
  mark.style.transform = `translateY(${-p * 40}%)`;
  night.style.opacity = ease(2.35, 2.95, p) * (1 - ease(3.2, 3.9, p));
}

try { start(); } catch (e) {
  // No WebGL: the still picture stays, and the text works as usual.
  console.warn('3D scene unavailable:', e.message);
  const go = () => { const p = position(); page(p); $('.poster').style.opacity = clamp(1 - p * 2); };
  addEventListener('scroll', go, { passive: true }); go();
}

function start() {
  const gl = new T.WebGLRenderer({ canvas, antialias: true, alpha: true });
  gl.toneMapping = T.NeutralToneMapping;
  gl.shadowMap.enabled = true;
  gl.shadowMap.type = T.PCFSoftShadowMap;
  const scene = new T.Scene(), cam = new T.PerspectiveCamera(30, 1, .1, 80);

  // A small studio to reflect: blue sky, a big soft light above left, a strip on the right.
  const studio = new T.Scene();
  const glow = (c, k, w, h, x, y, z) => { const m = new T.Mesh(new T.PlaneGeometry(w, h), new T.MeshBasicMaterial({ color: new T.Color(c).multiplyScalar(k), side: 2 })); m.position.set(x, y, z); m.lookAt(0, 0, 0); studio.add(m); };
  studio.add(new T.Mesh(new T.SphereGeometry(20, 24, 16), new T.MeshBasicMaterial({ color: '#a9c8ff', side: 1 })));
  glow('#ffffff', 6, 12, 9, -6, 10, 7); glow('#dfeaff', 2.4, 3, 12, 11, 1, 4); glow('#2f66e0', 1, 24, 24, 0, -12, 0);
  scene.environment = new T.PMREMGenerator(gl).fromScene(studio, .03).texture;

  const sun = new T.DirectionalLight('#fff6e8', 1.9);
  sun.position.set(-5, 8, 7); sun.castShadow = true; sun.shadow.mapSize.set(1024, 1024); sun.shadow.radius = 6; sun.shadow.normalBias = .04;
  Object.assign(sun.shadow.camera, { left: -6, right: 6, top: 6, bottom: -6 });
  scene.add(sun);
  const rig = new T.Group(); scene.add(rig);
  const solid = m => { m.castShadow = m.receiveShadow = true; return m; };

  // The app icon's outline, as a distance from its middle for every angle.
  const N = 220, blobs = [[-83, -10, 60], [7, -55, 80], [84, -17, 58], [-98, 20, 45], [97, 20, 45]];
  let edge = Array.from({ length: N }, (_, i) => {
    const a = i / N * Math.PI * 2, x = Math.cos(a), y = Math.sin(a); let r = 0;
    for (const [cx, cy, R] of blobs) { const b = x * cx + y * cy, d = R * R - cx * cx - cy * cy + b * b; if (d >= 0) r = Math.max(r, b + Math.sqrt(d)); }
    if (y > 0 && Math.abs(x * 65 / y) < 98) r = Math.max(r, 65 / y);
    return r / 70;
  });
  for (let k = 0; k < 3; k++) edge = edge.map((r, i) => (edge[(i + N - 1) % N] + 2 * r + edge[(i + 1) % N]) / 4);

  // Sweeps a profile around that outline. Each point: [distance in from the edge, height, scale].
  function loft(profile) {
    const pos = [], idx = [];
    profile.forEach(([inset, y, s = 1], k) => edge.forEach((r, i) => {
      const a = i / N * Math.PI * 2, d = (r - inset) * s;
      pos.push(Math.cos(a) * d, y, Math.sin(a) * d);
      if (k) { const j = (i + 1) % N, A = (k - 1) * N; idx.push(A + i, A + N + i, A + j, A + j, A + N + i, A + N + j); }
    }));
    const g = new T.BufferGeometry();
    g.setAttribute('position', new T.Float32BufferAttribute(pos, 3)); g.setIndex(idx); g.computeVertexNormals();
    return g;
  }
  const arc = (inset, y, r, a, b, n = 10) => Array.from({ length: n + 1 }, (_, i) => { const t = mix(a, b, i / n); return [inset - Math.cos(t) * r, y + Math.sin(t) * r]; });
  const Q = Math.PI / 2, disc = (inset, y, h, out) => { const a = [0, .25, .5, .75, .92].map(s => [inset, y + h * (1 - s * s), Math.max(s, .001)]); return out ? a : a.reverse(); };

  const white = new T.MeshPhysicalMaterial({ color: '#ffffff', roughness: .34, clearcoat: .7, clearcoatRoughness: .22 });
  const blue = new T.MeshPhysicalMaterial({ color: '#1f5cf0', roughness: .3, clearcoat: 1, clearcoatRoughness: .1 });
  const tray = new T.Group(), lid = new T.Group(), cloud = new T.Group();
  tray.add(solid(new T.Mesh(loft([...disc(.3, -.8, 0, true), ...arc(.3, -.5, .3, -Q, 0), ...arc(.07, -.08, .07, 0, Q, 6), ...arc(.2, -.08, .06, Q, Math.PI, 5).map(([i, y]) => [i, y]), [.27, -.5]]), white)));
  tray.add(solid(new T.Mesh(loft([[.02, -.52], ...disc(.24, -.5, 0, false)]), blue)));
  lid.add(solid(new T.Mesh(loft([...disc(.08, .03, 0, true), ...arc(.07, .1, .07, -Q, 0, 6), ...arc(.36, .34, .36, 0, Q, 14), ...disc(.36, .7, .05, false)]), white)));
  const slot = solid(new T.Mesh(new T.CapsuleGeometry(.12, 1.75, 10, 24), blue));
  slot.rotation.z = Q; slot.position.set(0, .72, .16); lid.add(slot);
  cloud.add(tray, lid); rig.add(cloud);

  // Textures drawn here, so there are no image files to load.
  function paint(w, h, draw) { const c = document.createElement('canvas'); c.width = w; c.height = h; draw(c.getContext('2d'), w, h); const t = new T.CanvasTexture(c); t.colorSpace = T.SRGBColorSpace; t.anisotropy = 4; return t; }
  function beach(g, x, y, s) {
    g.save(); g.translate(x, y); g.scale(s, s); g.beginPath(); g.roundRect(0, 0, 1, 1, .1); g.clip();
    let f = g.createLinearGradient(0, 0, 0, .6); f.addColorStop(0, '#ff8f5a'); f.addColorStop(1, '#ffd79a'); g.fillStyle = f; g.fillRect(0, 0, 1, 1);
    g.fillStyle = '#fff4d8'; g.beginPath(); g.arc(.64, .44, .14, 0, 7); g.fill();
    g.fillStyle = '#b8476a'; g.beginPath(); g.moveTo(0, .4); g.quadraticCurveTo(.2, .3, .46, .55); g.lineTo(0, .56); g.fill();
    g.fillStyle = '#1b7f9c'; g.fillRect(0, .54, 1, .5); g.fillStyle = '#ffe3b0'; g.fillRect(.56, .58, .17, .02); g.fillRect(.59, .63, .1, .02);
    g.fillStyle = '#fff'; g.beginPath(); g.moveTo(0, .8); g.quadraticCurveTo(.5, .6, 1, .75); g.lineTo(1, 1); g.lineTo(0, 1); g.fill();
    g.fillStyle = '#f6cf95'; g.beginPath(); g.moveTo(0, .84); g.quadraticCurveTo(.5, .65, 1, .79); g.lineTo(1, 1); g.lineTo(0, 1); g.fill();
    g.restore();
  }
  const tints = ['#8fb6ff', '#0a1c52', '#c9dcff', '#5b8df5', '#2453c9', '#a9c6ff', '#7aa4f7', '#17348f', '#dbe7ff'];
  const library = (cols, bar) => (g, w, h) => {
    g.fillStyle = '#f3f7ff'; g.fillRect(0, 0, w, h);
    g.fillStyle = '#0a1c52'; g.font = `700 ${bar * .5}px Figtree,sans-serif`; g.fillText('Library', bar * .4, bar * .78);
    const gap = w * .025, s = (w - gap * (cols + 1)) / cols;
    for (let y = bar * 1.15, n = 0; y < h; y += s + gap) for (let c = 0; c < cols; c++, n++) {
      const x = gap + c * (s + gap);
      if (n === 1) beach(g, x, y, s); else { g.fillStyle = tints[n * 4 % 9]; g.beginPath(); g.roundRect(x, y, s, s, s * .1); g.fill(); }
    }
  };
  function slab(w, h, d, r, mat) {
    const b = Math.min(d * .45, .05), s = new T.Shape(), x = w / 2 - b, y = h / 2 - b; r = Math.max(r - b, .01);
    s.moveTo(-x + r, -y); s.lineTo(x - r, -y); s.absarc(x - r, -y + r, r, -Q, 0); s.lineTo(x, y - r); s.absarc(x - r, y - r, r, 0, Q); s.lineTo(-x + r, y); s.absarc(-x + r, y - r, r, Q, Q * 2); s.lineTo(-x, -y + r); s.absarc(-x + r, -y + r, r, Q * 2, Q * 3);
    const g = new T.ExtrudeGeometry(s, { depth: d - 2 * b, bevelSize: b, bevelThickness: b, bevelSegments: 5, curveSegments: 10 }); g.translate(0, 0, -(d - 2 * b) / 2);
    return solid(new T.Mesh(g, mat));
  }
  function screen(w, h, r, map) {
    const s = new T.Shape(), x = w / 2, y = h / 2;
    s.moveTo(-x + r, -y); s.lineTo(x - r, -y); s.absarc(x - r, -y + r, r, -Q, 0); s.lineTo(x, y - r); s.absarc(x - r, y - r, r, 0, Q); s.lineTo(-x + r, y); s.absarc(-x + r, y - r, r, Q, Q * 2); s.lineTo(-x, -y + r); s.absarc(-x + r, -y + r, r, Q * 2, Q * 3);
    const g = new T.ShapeGeometry(s, 10), uv = g.attributes.uv; for (let i = 0; i < uv.count; i++) uv.setXY(i, uv.getX(i) / w + .5, uv.getY(i) / h + .5);
    return new T.Mesh(g, new T.MeshBasicMaterial({ map, toneMapped: false }));
  }
  const metal = c => new T.MeshPhysicalMaterial({ color: c, roughness: .32, metalness: .55, clearcoat: .5 });

  // Devices
  const laptop = new T.Group(), hinge = new T.Group(), silver = metal('#cfd9ee'), black = metal('#0b1230');
  const deck = slab(2.7, 1.75, .13, .14, silver); deck.rotation.x = -Q; deck.position.set(0, 0, .87); laptop.add(deck);
  const keys = slab(2.3, .82, .02, .06, black); keys.rotation.x = -Q; keys.position.set(0, .066, .62); laptop.add(keys);
  const pad = slab(.85, .5, .02, .05, metal('#b9c6e2')); pad.rotation.x = -Q; pad.position.set(0, .066, 1.38); laptop.add(pad);
  const back = slab(2.7, 1.75, .09, .14, silver), glass = slab(2.6, 1.65, .03, .1, black); back.position.y = glass.position.y = .9; glass.position.z = .045;
  const lcd = screen(2.44, 1.49, .05, paint(976, 596, library(6, 74))); lcd.position.set(0, .9, .075); hinge.add(back, glass, lcd); hinge.position.set(0, .07, 0); laptop.add(hinge);
  function handset(w, h, d, r, body, bezel, top, cols) {
    const g = new T.Group(), f = slab(w, h, d, r, body); g.add(f);
    const face = slab(w - .05, h - .05, .03, r - .03, black); face.position.z = d / 2; g.add(face);
    const sw = w - bezel * 2, sh = h - top * 2, s = screen(sw, sh, Math.max(.02, r - bezel), paint(400, Math.round(400 * sh / sw), library(cols, 74))); s.position.z = d / 2 + .024; g.add(s);
    return g;
  }
  const phone = handset(1.02, 2.12, .13, .17, metal('#2a62e8'), .055, .055, 3);
  const old = handset(1.02, 1.84, .2, .1, metal('#e9eefb'), .07, .27, 3);
  const knob = new T.Mesh(new T.CylinderGeometry(.075, .075, .03, 28), silver); knob.rotation.x = Q; knob.position.set(0, -.78, .125); old.add(knob);
  const ear = slab(.24, .035, .02, .017, silver); ear.position.set(0, .78, .125); old.add(ear);
  const devices = [
    { g: laptop, at: [-1.35, -1, -.35], turn: [.12, .3], top: 2.35 },
    { g: phone, at: [.83, .02, .35], turn: [0, -.12], top: 1.5 },
    { g: old, at: [2.07, -.1, .1], turn: [0, -.38], top: 1.38 },
  ];
  devices.forEach((d, i) => { const w = new T.Group(); w.add(d.g); d.w = w; w.userData.i = i; rig.add(w); });

  // The photo
  const photo = new T.Group(), paper = slab(.86, .86, .07, .13, new T.MeshPhysicalMaterial({ color: '#fff', roughness: .5 }));
  const print = screen(.74, .74, .08, paint(512, 512, g => beach(g, 0, 0, 512))); print.position.z = .037; photo.add(paper, print); rig.add(photo);
  const at = new T.Vector3(), goal = new T.Vector3(), from = new T.Vector3(); let hop = 1, was = home, tone = 1;

  // Size, pointer, drag
  let W = 0, H = 0, tall = false, sharp = 2, slow = 0, count = 0;
  function fit() {
    W = stage.clientWidth; H = stage.clientHeight; const a = W / H; tall = narrow.matches;
    gl.setPixelRatio(Math.min(devicePixelRatio, sharp)); gl.setSize(W, H, false); cam.aspect = a;
    cam.position.z = Math.max(14, (tall ? 5.5 : 12.4) / (2 * Math.tan(Math.PI / 12) * a)); cam.updateProjectionMatrix();
  }
  let yaw = 0, spin = 0, drag = null, mx = 0, my = 0, lx = 0, ly = 0;
  const ray = new T.Raycaster(), v2 = new T.Vector2();
  const under = e => { v2.set(e.clientX / W * 2 - 1, 1 - e.clientY / H * 2); ray.setFromCamera(v2, cam); const h = ray.intersectObjects(devices.map(d => d.w), true)[0]; if (!h) return -1; let o = h.object; while (o.userData.i === undefined) o = o.parent; return o.userData.i; };
  const choosing = () => p > 1.6 && p < 2.4;
  canvas.addEventListener('pointerdown', e => { drag = { x: e.clientX, moved: 0 }; canvas.setPointerCapture(e.pointerId); });
  canvas.addEventListener('pointermove', e => {
    if (drag) { const dx = e.clientX - drag.x; drag.x = e.clientX; drag.moved += Math.abs(dx); spin = dx * .008; yaw += spin; }
    else canvas.style.cursor = choosing() ? (under(e) < 0 ? 'default' : 'pointer') : '';
  });
  canvas.addEventListener('pointerup', e => { if (drag && drag.moved < 6 && choosing()) { const i = under(e); if (i >= 0) keepOn(i); } drag = null; });
  canvas.addEventListener('pointercancel', () => { drag = null; });
  addEventListener('pointermove', e => { if (e.pointerType === 'mouse') { mx = e.clientX / innerWidth - .5; my = e.clientY / innerHeight - .5; } });

  let p = position(), last = 0, born = 0, seen = true;
  function frame(now) {
    // On a device that can't keep up (under about 40 frames a second), draw fewer pixels.
    if (last && now - last < 250) { slow += now - last; if (++count === 45) { if (slow / count > 25 && sharp > 1) { sharp = sharp > 1.5 ? 1.5 : 1; fit(); } slow = count = 0; } }
    const dt = Math.min((now - last) / 1000 || .016, .05); last = now; born ||= now;
    const k = still ? 1 : 1 - Math.exp(-dt * 9);
    p = Math.abs(position() - p) < .0005 ? position() : mix(p, position(), k); page(p);
    const t = still ? 0 : now / 1000, intro = still ? 1 : 1 - Math.pow(1 - clamp((now - born) / 1300), 4);
    lx = mix(lx, still ? 0 : mx, k * .5); ly = mix(ly, still ? 0 : my, k * .5);
    if (!drag) { yaw += spin; spin *= .94; yaw -= Math.round(yaw / (2 * Math.PI)) * 2 * Math.PI; yaw *= 1 - (.5 + ease(0, .6, p) * 6) * dt; }

    const closing = ease(3.1, 3.95, p), open = ease(.12, .95, p) * (1 - closing), gone = ease(1.15, 1.8, p) * (1 - ease(3.07, 3.45, p)), side = ease(.1, .9, p);
    rig.position.set(tall ? 0 : side * 2.55, tall ? mix(-.75, 1.75, side) : mix(-.42, 0, side), 0);

    const out = open * .85 + gone * 4.4, size = mix(mix(tall ? 1.18 : 1.62, .86, side), tall ? 1.05 : 1.2, closing);
    cloud.scale.setScalar(size * mix(.7, 1, intro));
    cloud.rotation.set(mix(.92, .62, open) + ly * .3 + Math.sin(t * .9) * .02, 0, 0);
    const turn = -.42 + yaw + lx * .55 + Math.sin(t * .6) * .05 + (1 - intro) * -2.6 + closing * .84;
    lid.rotation.set(open * -.22, turn, open * .1); tray.rotation.y = turn;
    // Apart along the screen's own up, so both halves stay in view.
    const c = Math.cos(cloud.rotation.x), s = Math.sin(cloud.rotation.x), up = out * (tall ? 2 : 2.45) / size, down = -out * 2.35 / size;
    lid.position.set(0, up * c, -up * s); tray.position.set(0, down * c, -down * s);
    lid.position.y += Math.sin(t * 1.2) * .04 * open;

    const show = ease(.32, .98, p) * (1 - ease(3.2, 3.72, p)), sleep = ease(2.3, 2.85, p) * (1 - ease(3, 3.25, p));
    devices.forEach((d, i) => {
      const e = ease(i * .1, .8 + i * .1, show), big = 1 + .2 * gone * (tall ? 0 : 1);
      d.w.visible = e > .01; d.w.scale.setScalar(mix(.15, big, e));
      d.w.position.set(d.at[0] * e * big, mix(-.9 * open, d.at[1] * big, e) + Math.sin(t * 1.1 + i * 1.7) * .045 * e, d.at[2] * e);
      d.w.rotation.set(d.turn[0] + ly * .25, d.turn[1] + lx * .5 + (1 - e) * 2.4, 0);
    });
    hinge.rotation.x = mix(-.2, 1.55, sleep); lcd.visible = sleep < .8;
    if (was !== home) { was = home; from.copy(at); hop = 0; }
    hop = still ? 1 : Math.min(1, hop + dt / .75);
    const d = devices[home], big = 1 + .2 * gone * (tall ? 0 : 1), h = 1 - Math.pow(1 - hop, 3);
    goal.set(d.at[0] * big, d.at[1] * big + (home ? d.top : mix(d.top, .75, sleep)) * big, d.at[2] + (home ? .15 : mix(.1, .9, sleep)));
    if (hop < 1) { at.lerpVectors(from, goal, h); at.y += Math.sin(h * Math.PI) * .55; at.z += Math.sin(h * Math.PI) * .6; } else at.copy(goal);
    const pop = ease(1.35, 1.85, p) * (1 - ease(3.1, 3.4, p));
    photo.visible = pop > .01; photo.scale.setScalar(pop); photo.position.lerpVectors(d.w.position, at, pop); photo.position.y += Math.sin(t * 1.5) * .04;
    photo.rotation.set(ly * .3, lx * .6 + Math.sin(t * .8) * .12 + h * Math.PI * 2, -.06);
    tone = mix(tone, home === 0 && sleep > .5 ? .28 : 1, k); print.material.color.setScalar(tone);

    const dark = +night.style.opacity; scene.environmentIntensity = mix(.95, .42, dark); sun.intensity = mix(1.9, .5, dark);
    gl.render(scene, cam);
    document.documentElement.classList.add('live');
    if (seen) requestAnimationFrame(frame);
  }
  new ResizeObserver(fit).observe(stage); fit();
  new IntersectionObserver(([e]) => { const on = e.isIntersecting; if (on && !seen) { seen = true; last = 0; requestAnimationFrame(frame); } else seen = on; }).observe(stage);
  requestAnimationFrame(frame);
}
