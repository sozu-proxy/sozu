// The lie of the land: the thirteen places, the paths between them, and what
// belongs to none of them.
import { C, THREE, V, curve, fuse, hash, lerp, lineMat, placed } from '../kit.js';

/** The way of a request, from the gate to the line that tells it. */
export const TRIP = ['gate', 'river', 'rules', 'arcade', 'lanterns', 'pavilion'];

/**
 * The places, in the order of the visit. `sign` is where the name hangs, `map`
 * where its number goes on the map, `stop` where the visitor stands (`tall`:
 * on a phone held upright).
 */
export const PLACES = [
  {
    id: 'gate',
    sign: [-1.2, 6.4, 30],
    map: [5.6, 35.4],
    stop: { at: [-1.1, 38.6], y: 2.6, look: [-1, 2.2, 26] },
    tall: { at: [-1.1, 41.5], y: 3, look: [-1.1, 2.1, 26] },
  },
  {
    id: 'river',
    sign: [-13.4, 4.2, 10.2],
    map: [-14, 9.4],
    stop: { at: [-4.4, 19.8], y: 2.6, look: [-12.6, 1.2, 11] },
  },
  {
    id: 'rules',
    sign: [16.4, 6.6, 14.8],
    map: [17, 14.8],
    stop: { at: [3.6, 16.4], y: 3.5, look: [16.4, 1, 14.6] },
    tall: { at: [3.4, 16.2], y: 5, look: [15.6, 1.5, 14.6] },
  },
  { id: 'arcade', sign: [6.6, 4.8, -6], map: [12.6, -7.4], stop: { at: [10.9, 3.6], y: 2.4, look: [6.6, 1.6, -7] } },
  {
    id: 'lanterns',
    sign: [8.2, 5.2, -36],
    map: [17.5, -39.4],
    stop: { at: [-1.6, -26], y: 2.4, look: [8, 1, -35.4] },
  },
  {
    id: 'waters',
    sign: [-27.5, 4.8, 14.5],
    map: [-31, 6],
    stop: { at: [-20.6, 15.2], y: 2.6, look: [-28, 0.9, 13.8] },
  },
  {
    id: 'pavilion',
    sign: [27.2, 9.2, 0.9],
    map: [31.6, 8.8],
    stop: { at: [20.4, 2.8], y: 2.4, look: [27.2, 2.8, 0.9] },
    tall: { at: [19.2, 3], y: 2.6, look: [27.2, 2.8, 0.9] },
  },
  { id: 'quay', sign: [24, 4.4, -18], map: [31, -26], stop: { at: [23.2, -9.4], y: 2.8, look: [24.6, 0.7, -19] } },
  {
    id: 'stone',
    sign: [1.6, 5.8, 5.4],
    map: [0.6, -1.6],
    stop: { at: [9.6, 9.4], y: 2.6, look: [1.6, 1.4, 5] },
    tall: { at: [10.7, 7.6], y: 2.8, look: [1.6, 1.5, 5] },
  },
  {
    id: 'workshop',
    sign: [-22, 6.6, -28],
    map: [-31, -27],
    stop: { at: [-13.4, -25.2], y: 2.4, look: [-22, 1.8, -28] },
  },
  {
    id: 'moon',
    sign: [-25, 5, -52],
    map: [-33.5, -52],
    stop: { at: [-23.4, -41.4], y: 3, look: [-25.2, 0.7, -52] },
  },
  { id: 'tomorrow', sign: [3, 7.4, -58], map: [12.5, -58], stop: { at: [2, -43.4], y: 2.6, look: [2.6, 2.2, -57] } },
  {
    id: 'hill',
    sign: [20, 6.4, 29],
    map: [28, 33],
    stop: { at: [11.4, 26.6], y: 2.4, look: [20, 2.8, 29] },
    tall: { at: [7.6, 26.5], y: 2.6, look: [20, 3, 29] },
  },
].map((place, i) => ({ ...place, n: i + 1 }));

/** The main loop first, then the paths that leave it: `[points, stones]`. */
const WAYS = [
  [
    [
      [-1.2, 43],
      [-1.2, 34],
      [-1.2, 27],
      [-1.8, 21],
      [2.6, 17.4],
      [7, 13.6],
      [10.6, 8],
      [10.6, 2],
      [8.4, -4],
      [4.8, -9.6],
      [0.2, -14.4],
      [-3.2, -19.6],
      [-1.4, -27],
      [0.4, -33],
    ],
    60,
    0.5,
  ],
  [
    [
      [-1.8, 21],
      [-4.6, 19.7],
      [-7, 19.2],
      [-11.8, 17],
      [-17, 15.6],
      [-21.6, 14.9],
    ],
    17,
    0.42,
  ],
  [
    [
      [7, 13.6],
      [8.4, 14.3],
      [10, 14.8],
    ],
    5,
    0.42,
  ],
  [
    [
      [10.6, 5.5],
      [16, 3.6],
      [21, 2.6],
    ],
    11,
    0.42,
  ],
  [
    [
      [21, 2.6],
      [22.4, -3],
      [22.7, -8],
      [23.4, -13],
    ],
    13,
    0.42,
  ],
  [
    [
      [-3.2, -19.6],
      [-9, -22.6],
      [-14.6, -25.6],
      [-18, -27],
    ],
    12,
    0.42,
  ],
  [
    [
      [0.4, -33],
      [0.8, -38],
      [2, -45],
    ],
    9,
    0.42,
  ],
  [
    [
      [-18, -27],
      [-21.6, -33.6],
      [-23, -38],
      [-23.8, -43.6],
    ],
    13,
    0.42,
  ],
  [
    [
      [-23.8, -43.6],
      [-17, -46],
      [-8, -46.6],
      [2, -45],
    ],
    18,
    0.42,
  ],
  [
    [
      [-1.6, 25.6],
      [3, 27.2],
      [8, 26.4],
      [12.6, 27],
    ],
    11,
    0.42,
  ],
];

export const LINES = WAYS.map(([line]) => line);

/** A pavilion: four posts and a roof. */
export function pavilion(k, x, z, s, rot) {
  const roof = new THREE.ConeGeometry(4.6, 1.9, 4, 10, true);
  const p = roof.attributes.position;
  for (let i = 0; i < p.count; i++) p.setY(i, p.getY(i) + 0.5 * (1 - (p.getY(i) + 0.95) / 1.9) ** 3);
  roof.computeVertexNormals();
  const parts = [
    [new THREE.BoxGeometry(5.4, 0.3, 4.4), placed(0, 0.15, 0)],
    [roof, placed(0, 3.6, 0, 0, Math.PI / 4).multiply(new THREE.Matrix4().makeScale(1, 1, 0.84))],
  ];
  for (const a of [-1, 1])
    for (const b of [-1, 1]) parts.push([new THREE.CylinderGeometry(0.09, 0.11, 2.6, 12), placed(a * 2.2, 1.6, b * 1.7)]);
  const m = new THREE.Mesh(fuse(parts), lineMat({ step: 0.13, k: 0.36, rim: 1.2, side: THREE.DoubleSide }));
  m.position.set(x, 0, z);
  m.rotation.y = rot;
  m.scale.setScalar(s);
  k.add(m);
  k.ring(x, z, 3.1 * s, { color: C.line, glow: 0.1, outer: 5 * s });
}

/** An arched bridge. */
function bridge(k, x, z, rot, length) {
  const rise = u => 0.12 + 0.62 * (1 - u * u);
  const parts = [];
  for (let i = 0; i < 15; i++) {
    const u = (i / 14) * 2 - 1;
    const plank = new THREE.BoxGeometry((length / 15) * 0.86, 0.07, 1.7);
    parts.push([plank, placed((u * length) / 2, rise(u), 0, 0, 0, Math.atan((-0.62 * 2 * u) / (length / 2)))]);
  }
  for (const side of [-0.85, 0.85]) {
    const rail = Array.from({ length: 21 }, (_, i) => V(((i / 10 - 1) * length) / 2, 0.6 + rise(i / 10 - 1), side));
    parts.push([new THREE.TubeGeometry(new THREE.CatmullRomCurve3(rail), 30, 0.03, 5)]);
    for (const u of [-1, -0.5, 0, 0.5, 1])
      parts.push([new THREE.CylinderGeometry(0.03, 0.03, 0.66, 6), placed((u * length) / 2, 0.3 + rise(u), side)]);
  }
  const m = new THREE.Mesh(fuse(parts), lineMat({ step: 0.12, k: 0.5, rim: 1.4, side: THREE.DoubleSide }));
  m.position.set(x, 0, z);
  m.rotation.y = rot;
  k.add(m);
}

/** Build what is common to the whole garden. */
export function buildLand(garden) {
  const k = garden.zone('land');
  // The stones of the paths, in three bands: only those in the picture are drawn.
  const flat = WAYS.flatMap(([line, n, size]) => {
    const path = curve(line.map(([x, z]) => V(x, 0, z)));
    return Array.from({ length: n }, (_, i) => {
      const p = path.getPointAt(i / (n - 1));
      const d = path.getTangentAt(i / (n - 1));
      const off = i % 2 ? 0.2 : -0.2;
      return { x: p.x + d.z * off, z: p.z - d.x * off, r: size * (0.86 + 0.3 * hash(i, n)) };
    });
  });
  for (const [from, to] of [
    [-99, -24],
    [-24, 6],
    [6, 99],
  ])
    k.steps(flat.filter(({ z }) => z >= from && z < to));
  // The river, from the gate to the lanterns.
  k.river(
    [
      [-9, 60],
      [-7.5, 34],
      [-10, 22],
      [-6, 11],
      [-9.5, 0],
      [-5, -10],
      [2, -18],
      [4, -27],
    ],
    { w: 2.3, op: 0.9 },
  );
  bridge(k, -7.2, 19.1, 0.24, 5);
  k.stones([
    [-46, -40, 5, 2],
    [42, -46, 6, 4],
    [-44, 34, 4.4, 1],
    [49, 22, 5, 3],
    [-6, -78, 5.6, 6],
    [27, -72, 6, 8],
    [38, 44, 3.4, 5],
    [-52, -8, 4, 7],
  ]);
  k.points(700, (i, r) => [(r() - 0.5) * 100, 0.3 + r() * 9, 40 - r() * 104, 0.3 + r() * r() * 1.4], {
    size: 0.05,
    op: 0.3,
    move: 0.35,
  });
}
