// What the garden is made of: its colours, its materials, and the objects that
// every place shares. It comes from the film on Sōzu and keeps its rules: a
// basin is a buffer, a bamboo is back pressure, a stone is a process, a gate is
// a check, a lantern is a backend, the ivory drop is the request of the
// visitor, and vermilion is an order that changes the configuration, only that.
import * as THREE from 'three';
export { THREE };

export const C = {
  bg: new THREE.Color('#062028'),
  bg2: new THREE.Color('#0e3f47'),
  line: new THREE.Color('#8fc9b1'), // celadon: the structure
  aqua: new THREE.Color('#74dfe6'), // clear water: the traffic
  ivory: new THREE.Color('#f6e9cc'), // the request of the visitor
  verm: new THREE.Color('#e4502f'), // an order of configuration
  lume: new THREE.Color('#cfeedd'), // a lantern that is lit
  pale: new THREE.Color('#eef3ec'),
};

export const V = (x, y, z) => new THREE.Vector3(x, y, z);
export const clamp = (x, a = 0, b = 1) => Math.min(b, Math.max(a, x));
export const lerp = (a, b, u) => a + (b - a) * u;
/** 0 to 1 while `t` goes from `a` to `b`. */
export const seg = (t, a, b) => clamp((t - a) / (b - a));
/** `seg`, eased at both ends. */
export const ss = (t, a, b) => {
  const u = seg(t, a, b);
  return u * u * (3 - 2 * u);
};
/** Comes at `a`, goes at `b`, `f` being the time of each move. */
export const bump = (t, a, b, f = 0.6) => ss(t, a, a + f) * (1 - ss(t, b - f, b));
/** A fixed draw between 0 and 1: two visits show the same garden. */
export const hash = (n, m = 0) => {
  const s = Math.sin(n * 127.1 + m * 311.7) * 43758.5453;
  return s - Math.floor(s);
};
const rng = seed => {
  let s = (seed * 7919 + 13) % 2147483647;
  return () => (s = (s * 16807) % 2147483647) / 2147483647;
};
export const curve = (points, closed = false) =>
  new THREE.CatmullRomCurve3(
    points.map(p => (p.isVector3 ? p : V(...p))),
    closed,
    'centripetal',
  );
/** Bring `from` closer to `to`, the same way at every frame rate. */
export const ease = (from, to, dt, time = 0.25) => to + (from - to) * Math.exp(-dt / time);

const TIME = { value: 0 }; // shared by every material
const FOG = { value: 0.62 };
/** How thick the fog is: 0.62 on the ground, less seen from the sky. */
export const setFog = k => {
  FOG.value = k;
};
const VIEW = { height: 900 }; // in pixels, for the size of the points
export const setViewHeight = h => {
  VIEW.height = h;
};

/* ---------- shaders ---------- */

const NOISE = `
float h21(vec2 p){p=fract(p*vec2(123.34,456.21));p+=dot(p,p+45.32);return fract(p.x*p.y);}
float n2(vec2 p){vec2 i=floor(p),f=fract(p);f=f*f*(3.-2.*f);
  return mix(mix(h21(i),h21(i+vec2(1,0)),f.x),mix(h21(i+vec2(0,1)),h21(i+vec2(1,1)),f.x),f.y);}`;
const FOGGED = `uniform float fogK;
vec3 fogc(vec3 c,float d,vec3 a,vec3 b){float k=1.-exp(-pow(d*.021*fogK,1.9));return mix(c,mix(b,a,smoothstep(20.,75.,d*fogK)),k);}`;
const PLACED = `
#ifdef USE_INSTANCING
  mat4 place=modelMatrix*instanceMatrix;
#else
  mat4 place=modelMatrix;
#endif
  vec4 p=place*vec4(position,1.);`;

/** A dark volume with contour lines and a lit edge. */
export function lineMat(o = {}) {
  return new THREE.ShaderMaterial({
    transparent: !!o.ghost,
    depthWrite: !o.ghost,
    side: o.side ?? THREE.FrontSide,
    uniforms: {
      line: { value: (o.c || C.line).clone() },
      bg: { value: C.bg },
      bg2: { value: C.bg2 },
      step_: { value: o.step || 0.16 },
      k: { value: o.k ?? 0.5 },
      rim: { value: o.rim ?? 0.9 },
      axis: { value: o.axis || V(0, 1, 0) },
      lamp: { value: o.lamp || V(0, -99, 0) },
      lampK: { value: o.lampK ?? 0 },
      lampC: { value: (o.lampC || C.aqua).clone() },
      gl: { value: new THREE.Color(0, 0, 0) },
      dim: { value: 1 },
      cut: { value: 1e5 },
      gh: { value: o.ghost ? 1 : 0 },
      op: { value: 1 },
      thru: { value: o.thru || 0 },
      fogK: FOG,
    },
    vertexShader: `varying vec3 w,n,l;void main(){${PLACED}w=p.xyz;l=position;n=normalize(mat3(place)*normal);gl_Position=projectionMatrix*viewMatrix*p;}`,
    fragmentShader: `varying vec3 w,n,l;uniform vec3 line,bg,bg2,axis,lamp,lampC,gl;uniform float step_,k,rim,lampK,dim,cut,gh,op,thru;${NOISE}${FOGGED}
    void main(){ if(w.y>cut)discard;
      vec3 N=normalize(n),V=normalize(cameraPosition-w);if(!gl_FrontFacing)N=-N;float fr=pow(1.-max(dot(N,V),0.),2.6);
      float u=dot(l,axis)/step_;float fw=max(fwidth(u),1e-4);float s=abs(fract(u)-.5);
      float li=(1.-smoothstep(.05,.05+fw,s))*(1.-smoothstep(.5,1.4,fw));
      float up=.5+.5*N.y;vec3 col=mix(bg*.75,bg2*.72,up*.75);
      col+=(line+gl)*(li*k*(.35+.65*up)+fr*rim*.5)*dim+gl*.12*dim;
      if(lampK>0.){vec3 L=lamp-w;float dl=length(L);float nl=dot(N,L/dl);col+=lampC*lampK*max(nl,-nl*thru)*(1.+li*.5*thru)*.55/(1.+dl*dl*.22);}
      col+=vec3(.8,1.,.95)*(1.-smoothstep(0.,.07,cut-w.y))*1.1;
      col=fogc(col,length(w-cameraPosition),bg,bg2*.78);
      float a=1.;
      if(gh>.5){float q=axis.y>.5?atan(l.z,l.x)*3.5:dot(l,vec3(1.))*3.;float ds=step(.42,fract(q));
        a=clamp(li*1.5*ds+fr*.55*ds,0.,1.)*.95;col=(line+gl)*(.55+.6*fr)*dim;}
      gl_FragColor=vec4(col,a*op);}`,
  });
}

const glowMat = (c, k = 1, o = 1) =>
  new THREE.MeshBasicMaterial({ color: new THREE.Color(c).multiplyScalar(k), transparent: o < 1, opacity: o });

/** Circles raked in the sand that the shader draws at once: the nearest ones. */
const RINGS = 28;

function groundMat() {
  const four = () => ({ value: Array.from({ length: RINGS }, () => new THREE.Vector4()) });
  return new THREE.ShaderMaterial({
    transparent: true,
    uniforms: {
      t: TIME,
      nr: { value: 0 },
      ra: four(),
      rb: four(),
      bg: { value: C.bg },
      bg2: { value: C.bg2 },
      line: { value: C.line },
      spot: { value: new THREE.Vector4(0, 0, 1, 0) },
      spotC: { value: C.aqua.clone() },
      amp: { value: 1 },
      pulse: { value: 1 },
      wave: { value: 1 },
      dir: { value: 0 },
      op: { value: 1 },
      fogK: FOG,
    },
    vertexShader: `varying vec3 w;void main(){vec4 p=modelMatrix*vec4(position,1.);w=p.xyz;gl_Position=projectionMatrix*viewMatrix*p;}`,
    fragmentShader: `varying vec3 w;uniform float t,amp,pulse,wave,dir,op;uniform int nr;uniform vec4 ra[${RINGS}],rb[${RINGS}],spot;uniform vec3 bg,bg2,line,spotC;${NOISE}${FOGGED}
    void main(){vec2 p=w.xz;float cd=cos(dir),sd=sin(dir);vec2 r=vec2(cd*p.x-sd*p.y,sd*p.x+cd*p.y);
      float f=r.y*.94+wave*(.42*sin(r.x*.17)+.2*sin(r.x*.41+1.7));float ring=0.,id=0.;vec3 water=vec3(0.);
      for(int i=0;i<${RINGS};i++){if(i>=nr)break;vec2 q=p-ra[i].xy;float d=length(q);if(ra[i].z>0.&&d<ra[i].w){f=d;ring=1.;id=ra[i].x;}water+=rb[i].rgb*exp(-max(d-ra[i].z,0.)*rb[i].w);}
      float u=f/.30;float fw=clamp(length(vec2(dFdx(u),dFdy(u))),1e-4,4.);
      float s=abs(fract(u)-.5);float l=1.-smoothstep(.10,.10+max(fw,.02),s);l*=1.-smoothstep(.45,1.3,fw);float avg=smoothstep(.45,1.3,fw)*.16;
      float g=.5+.5*n2(p*1.7);
      float row=floor(u);float ph=fract(h21(vec2(row,id))+(ring>.5?atan(p.y,p.x)*.16:r.x*.028)-t*.045);
      float pu=pow(smoothstep(.86,1.,ph),2.)*step(.72,h21(vec2(row*1.7,id+3.)))*pulse;
      vec3 col=mix(bg*1.25,bg2*.62,.35+.3*n2(p*.12))+vec3(.012,.02,.02)*(n2(p*46.)-.5);
      float side=smoothstep(.0,.5,fract(u))*(1.-smoothstep(.45,1.2,fw));col*=.86+.28*side;
      col+=line*(l*.30*g+avg*.5)*amp+line*l*pu*1.5;
      col+=water*(.55+.9*l+.35*side);
      float ds=length(p-spot.xy);col+=spotC*spot.w*exp(-pow(ds/spot.z,2.))*(.35+l);
      gl_FragColor=vec4(fogc(col,length(w-cameraPosition),bg,bg2*.78),op);}`,
  });
}

function waterMat() {
  return new THREE.ShaderMaterial({
    transparent: true,
    uniforms: {
      t: TIME,
      aqua: { value: C.aqua.clone() },
      bg2: { value: C.bg2 },
      r: { value: 1 },
      big: { value: 0 },
      hit: { value: new THREE.Vector2(0.1, 0.05) },
      act: { value: 1 },
    },
    vertexShader: `varying vec2 q;varying vec3 w;void main(){q=position.xy;vec4 p=modelMatrix*vec4(position,1.);w=p.xyz;gl_Position=projectionMatrix*viewMatrix*p;}`,
    fragmentShader: `varying vec2 q;varying vec3 w;uniform float t,r,big,act;uniform vec3 aqua,bg2;uniform vec2 hit;
    void main(){float d=length(q-hit);float rr=length(q)/r;float wv=sin(d*mix(26.,21.,big)-t*5.)*exp(-d*1.6)*act;float c=smoothstep(.35,1.,wv);
      vec3 V=normalize(cameraPosition-w);float gl=pow(1.-V.y,2.);vec3 col=mix(aqua*.42+bg2*.5,aqua*.92,gl*.7+.2*(1.-rr));
      col+=vec3(.75,1.,1.)*c*mix(.4,.75,big)+aqua*smoothstep(.93,1.,rr)*.55;col+=aqua*exp(-d*3.2)*big*.8*act;gl_FragColor=vec4(col,.96);}`,
  });
}

const dropMat = () =>
  new THREE.ShaderMaterial({
    transparent: true,
    uniforms: { bg: { value: C.bg }, bg2: { value: C.bg2 }, fogK: FOG },
    vertexShader: `attribute vec4 ic;varying vec4 c;varying vec3 n,w;void main(){c=ic;vec4 p=modelMatrix*instanceMatrix*vec4(position,1.);w=p.xyz;n=normalize(mat3(modelMatrix)*mat3(instanceMatrix)*normal);gl_Position=projectionMatrix*viewMatrix*p;}`,
    fragmentShader: `varying vec4 c;varying vec3 n,w;uniform vec3 bg,bg2;${FOGGED}
    void main(){if(c.a<.01)discard;vec3 N=normalize(n),V=normalize(cameraPosition-w);float d=max(dot(N,V),0.);float f=pow(1.-d,2.2);
      float hi=pow(max(dot(reflect(-V,N),normalize(vec3(-.4,.9,.35))),0.),40.);vec3 col=c.rgb*(.30+.32*d+1.05*f)+vec3(1.)*hi*1.1;
      col=fogc(col,length(w-cameraPosition),bg,bg2*.78);gl_FragColor=vec4(col,clamp(.55+.45*f+.3*d*max(1.,c.r*1.1),0.,1.)*c.a);}`,
  });

/** A thin tube where light runs. `head` and `tail` bound what is visible. */
const streamMat = (o, len) =>
  new THREE.ShaderMaterial({
    transparent: true,
    depthWrite: false,
    uniforms: {
      t: TIME,
      c: { value: (o.color || C.aqua).clone().multiplyScalar(o.k ?? 1) },
      head: { value: 1 },
      tail: { value: 0 },
      sp: { value: o.speed ?? 1.2 },
      dn: { value: o.density ?? 0.35 },
      op: { value: o.op ?? 0.9 },
      base: { value: o.base ?? 0.45 },
      flow: { value: o.flow ?? 1 },
      len: { value: len },
      gd: { value: o.ghost ? 1 : 0 },
      bg: { value: C.bg },
      bg2: { value: C.bg2 },
      fogK: FOG,
    },
    vertexShader: `varying vec2 u_;varying vec3 w,n;void main(){u_=uv;vec4 p=modelMatrix*vec4(position,1.);w=p.xyz;n=normalize(mat3(modelMatrix)*normal);gl_Position=projectionMatrix*viewMatrix*p;}`,
    fragmentShader: `varying vec2 u_;varying vec3 w,n;uniform float t,head,tail,sp,dn,op,base,flow,len,gd;uniform vec3 c,bg,bg2;${NOISE}${FOGGED}
    void main(){float u=u_.x;if(u>head||u<tail)discard;float s=u*len;if(gd>.5&&fract(s*1.7)>.52)discard;
      float f=pow(.5+.5*sin((s*dn-t*sp*dn)*6.28318),8.);float st=n2(vec2(s*3.-t*sp*3.,u_.y*5.));vec3 V=normalize(cameraPosition-w);float fr=pow(1.-abs(dot(normalize(n),V)),1.5);
      vec3 col=c*(base+flow*(f*1.1+.25*st)+.35*fr);col+=(c+.35)*exp(-(head-u)*len*3.)*step(head,.999)*1.2;
      gl_FragColor=vec4(fogc(col,length(w-cameraPosition),bg,bg2*.78),op*(.55+.45*clamp(f+fr,0.,1.)));}`,
  });

const riverMat = (o, len) =>
  new THREE.ShaderMaterial({
    transparent: true,
    depthWrite: false,
    side: THREE.DoubleSide,
    uniforms: {
      t: TIME,
      c: { value: (o.color || C.aqua).clone() },
      head: { value: 1 },
      tail: { value: 0 },
      sp: { value: o.speed ?? 1 },
      op: { value: o.op ?? 0.92 },
      wd: { value: o.w },
      len: { value: len },
      gd: { value: o.ghost ? 1 : 0 },
      bg: { value: C.bg },
      bg2: { value: C.bg2 },
      fogK: FOG,
    },
    vertexShader: `varying vec2 u_;varying vec3 w;void main(){u_=uv;vec4 p=modelMatrix*vec4(position,1.);w=p.xyz;gl_Position=projectionMatrix*viewMatrix*p;}`,
    fragmentShader: `varying vec2 u_;varying vec3 w;uniform float t,head,tail,sp,op,wd,len,gd;uniform vec3 c,bg,bg2;${NOISE}${FOGGED}
    void main(){float u=u_.x;float wob=.02*sin(u*len*2.3+t);if(u>head||u<tail)discard;float s=u*len,v=u_.y;float e=min(v,1.-v)*wd;
      float a=n2(vec2(s*.9-t*sp*1.6,v*wd*9.));float b=n2(vec2(s*2.4-t*sp*2.6,v*wd*17.+4.));float str=smoothstep(.62,.95,a*.6+b*.5);
      vec3 col=c*(.20+.22*a)+bg2*.35+c*str*.75+vec3(.7,1.,1.)*pow(str,3.)*.5;float ed=(1.-smoothstep(0.,.07,abs(e-.05-wob)));col+=(c+.12)*ed*.75;
      col+=(c+.4)*exp(-(head-u)*len*2.)*step(head,.999)*.9;float al=smoothstep(0.,.035,e);if(gd>.5){al*=ed*step(.45,fract(s*1.2));}
      gl_FragColor=vec4(fogc(col,length(w-cameraPosition),bg,bg2*.78),al*op);}`,
  });

const pointMat = o =>
  new THREE.ShaderMaterial({
    transparent: true,
    depthWrite: false,
    blending: THREE.AdditiveBlending,
    uniforms: {
      c: { value: new THREE.Color(o.color || '#9fd8c4') },
      z: { value: 1 },
      op: { value: o.op ?? 0.5 },
      t: TIME,
      mv: { value: o.move ?? 0 },
    },
    vertexShader: `attribute float s,dl;uniform float z,t,mv;void main(){vec3 q=position+mv*vec3(sin(t*.21+dl*60.),sin(t*.17+dl*90.)*.6,cos(t*.19+dl*70.));vec4 p=modelViewMatrix*vec4(q,1.);gl_PointSize=clamp(z*s/-p.z,1.,z*.09);gl_Position=projectionMatrix*p;}`,
    fragmentShader: `uniform vec3 c;uniform float op;void main(){float d=length(gl_PointCoord-.5)*2.;float k=exp(-d*d*3.5)-.03;if(k<0.)discard;gl_FragColor=vec4(c*k*op,k*op);}`,
  });

/* ---------- geometries, each made once ---------- */

const geometries = new Map();
const geo = (key, make) => {
  if (!geometries.has(key)) geometries.set(key, make());
  return geometries.get(key);
};

/** One geometry out of several, so that an object is one draw call. */
export function fuse(parts) {
  const position = [];
  const normal = [];
  const index = [];
  const at = V(0, 0, 0);
  for (const [geometry, matrix = new THREE.Matrix4()] of parts) {
    const base = position.length / 3;
    const [p, n] = [geometry.attributes.position, geometry.attributes.normal];
    const turn = new THREE.Matrix3().getNormalMatrix(matrix);
    for (let i = 0; i < p.count; i++) {
      position.push(...at.fromBufferAttribute(p, i).applyMatrix4(matrix));
      normal.push(...at.fromBufferAttribute(n, i).applyMatrix3(turn).normalize());
    }
    if (geometry.index) for (const i of geometry.index.array) index.push(base + i);
    else for (let i = 0; i < p.count; i++) index.push(base + i);
  }
  const fused = new THREE.BufferGeometry();
  fused.setAttribute('position', new THREE.Float32BufferAttribute(position, 3));
  fused.setAttribute('normal', new THREE.Float32BufferAttribute(normal, 3));
  fused.setIndex(index);
  return fused;
}
/** The matrix of a part: where it is, then how it turns. */
export const placed = (x, y, z, rx = 0, ry = 0, rz = 0) =>
  new THREE.Matrix4().makeRotationFromEuler(new THREE.Euler(rx, ry, rz)).setPosition(x, y, z);

function valueNoise(x, y, z) {
  const smooth = v => {
    v -= Math.floor(v);
    return v * v * (3 - 2 * v);
  };
  const [i, j, k] = [x, y, z].map(Math.floor);
  const [fx, fy, fz] = [x, y, z].map(smooth);
  const h = (a, b, c) => {
    const s = Math.sin(a * 127.1 + b * 311.7 + c * 74.7) * 43758.5453;
    return s - Math.floor(s);
  };
  let sum = 0;
  for (let a = 0; a < 2; a++)
    for (let b = 0; b < 2; b++)
      for (let c = 0; c < 2; c++) sum += h(i + a, j + b, k + c) * (a ? fx : 1 - fx) * (b ? fy : 1 - fy) * (c ? fz : 1 - fz);
  return sum;
}

const stoneGeo = (seed, flat, small) =>
  geo(`stone${seed}:${flat}:${small}`, () => {
    const g = small ? new THREE.SphereGeometry(1, 22, 12) : new THREE.SphereGeometry(1, 48, 32);
    const p = g.attributes.position;
    const v = V(0, 0, 0);
    for (let i = 0; i < p.count; i++) {
      v.fromBufferAttribute(p, i);
      const n =
        0.72 +
        0.5 * valueNoise(v.x * 1.3 + seed * 9 + 20, v.y * 1.3 + 20, v.z * 1.3 + 20) +
        0.14 * valueNoise(v.x * 3 + seed + 20, v.y * 3 + 20, v.z * 3 + 20);
      v.multiplyScalar(n);
      v.y *= (0.92 + 0.3 * hash(seed, 1)) * flat;
      p.setXYZ(i, v.x, v.y, v.z);
    }
    g.computeVertexNormals();
    return g;
  });

const lathe = (key, points, n) =>
  geo(key, () => {
    const g = new THREE.LatheGeometry(
      points.map(a => new THREE.Vector2(...a)),
      n,
    ).toNonIndexed();
    g.computeVertexNormals();
    return g;
  });

/** A beam of a gate, its two ends turned up by `rise`. */
const beamY = (z, rise) => rise * z ** 4;

const gateGeo = (w, h) =>
  geo(`gate${w}:${h}`, () => {
    const parts = [-1, 1].map(q => [new THREE.CylinderGeometry(0.075, 0.095, h, 16), placed(0, h / 2, (q * w) / 2, -q * 0.045)]);
    for (const [y, length, height, depth, rise] of [
      [h + 0.05, w * 1.56, 0.17, 0.24, 0.14],
      [h * 0.85, w * 1.2, 0.1, 0.14, 0],
    ]) {
      const g = new THREE.BoxGeometry(depth, height, length, 1, 1, 24);
      const p = g.attributes.position;
      for (let i = 0; i < p.count; i++) p.setY(i, p.getY(i) + beamY(p.getZ(i) / (length / 2), rise));
      g.computeVertexNormals();
      parts.push([g, placed(0, y, 0)]);
    }
    return fuse(parts);
  });

const gateEdgeGeo = (w, h) =>
  geo(`gateEdge${w}:${h}`, () => {
    const parts = [];
    for (const [y, length, height, depth, rise] of [
      [h + 0.05, w * 1.56, 0.17, 0.24, 0.14],
      [h * 0.85, w * 1.2, 0.1, 0.14, 0],
    ])
      for (const q of [-1, 1])
        for (const e of [-1, 1]) {
          const line = Array.from({ length: 13 }, (_, i) => {
            const z = -1 + i / 6;
            return V((e * depth) / 1.96, y + (q * height) / 2 + beamY(z, rise), (z * length) / 2);
          });
          parts.push([new THREE.TubeGeometry(new THREE.CatmullRomCurve3(line), 20, 0.008, 4)]);
        }
    return fuse(parts);
  });

const lanternGeo = () =>
  geo('lantern', () =>
    fuse(
      [
        [
          'la1',
          [
            [0, 0],
            [0.42, 0],
            [0.42, 0.1],
            [0.3, 0.2],
            [0, 0.2],
          ],
          6,
          0,
        ],
        [
          'la2',
          [
            [0.13, 0],
            [0.11, 0.35],
            [0.13, 0.74],
          ],
          12,
          0.18,
        ],
        [
          'la3',
          [
            [0, 0],
            [0.16, 0],
            [0.36, 0.12],
            [0.36, 0.19],
            [0, 0.19],
          ],
          6,
          0.9,
        ],
        [
          'la4',
          [
            [0.3, 0],
            [0.27, 0.04],
            [0.27, 0.05],
          ],
          6,
          1.09,
        ],
        [
          'la5',
          [
            [0.27, 0],
            [0.3, 0.03],
            [0, 0.03],
          ],
          6,
          1.44,
        ],
        [
          'la6',
          [
            [0, 0.02],
            [0.58, 0.05],
            [0.6, 0],
            [0.44, 0.14],
            [0.24, 0.27],
            [0.09, 0.34],
            [0.06, 0.34],
          ],
          6,
          1.46,
        ],
        [
          'la7',
          [
            [0, 0],
            [0.07, 0],
            [0.1, 0.06],
            [0.07, 0.13],
            [0.02, 0.2],
            [0, 0.2],
          ],
          10,
          1.79,
        ],
      ].map(([key, points, n, y]) => [lathe(key, points, n), placed(0, y, 0, 0, Math.PI / 6)]),
    ),
  );

/* ---------- the garden ---------- */

export class Garden {
  constructor() {
    this.root = new THREE.Scene();
    this.root.background = C.bg.clone();
    this.into = this.root; // where `add` puts what it is given
    this.shared = { rings: [], facing: [], points: [], labels: [] };
    this.sand = groundMat();
    this.floor = new THREE.Mesh(new THREE.PlaneGeometry(420, 420), this.sand);
    this.floor.rotation.x = -Math.PI / 2;
    this.floor.position.set(0, 0, -20);
    this.floor.renderOrder = -2;
    this.root.add(this.floor);
    this.maxRings = RINGS;
    this.ticks = 0;
  }

  /** The same garden, whose objects go in a group of their own: a place. */
  zone(name) {
    const group = new THREE.Group();
    group.name = name;
    this.into.add(group);
    return Object.assign(Object.create(this), { into: group });
  }

  add(object) {
    this.into.add(object);
    return object;
  }

  /** A halo on the sand. */
  spot(x, z, radius, strength, color) {
    this.sand.uniforms.spot.value.set(x, z, radius, strength);
    if (color) this.sand.uniforms.spotC.value.copy(color);
  }

  /** Circles raked around an object, with a glow. */
  ring(x, z, r, { outer = r * 1.95 + 0.2, color = C.aqua, glow = 0, fall = 1.05 } = {}) {
    const ring = { x, z, r, outer, color, fall, glow, into: this.into };
    this.shared.rings.push(ring);
    return ring;
  }

  /** What every solid object answers to. */
  handle(object, mats, extra = {}) {
    const top = extra.top ?? 4;
    const each = set => {
      for (const m of mats) set(m.uniforms);
      return object;
    };
    return Object.assign(
      object,
      {
        mats,
        /** Rises from the ground: 0 nothing, 1 whole. */
        grow(v) {
          object.visible = v > 0.001;
          const { y } = object.getWorldPosition(V(0, 0, 0));
          return each(u => (u.cut.value = v >= 1 ? 1e5 : y + top * object.scale.y * v - 0.001));
        },
        /** 1 as usual, 0 off. */
        dim: v => each(u => (u.dim.value = v)),
        /** A colour added to the lines. */
        glow: (c, k = 1) => each(u => u.gl.value.copy(c).multiplyScalar(k)),
      },
      extra,
    );
  }

  /** A stone: a process. */
  stone(x, z, r = 1.6, { seed = 0, flat = 1, ring = true, ghost = false, step = 0.085, y = 0 } = {}) {
    const m = lineMat({ step, rim: 0.8, ghost });
    const g = new THREE.Mesh(stoneGeo(seed % 9, flat, r < 0.4), m);
    g.scale.setScalar(r);
    g.position.set(x, y + r * 0.28 * flat, z);
    this.add(g);
    const R = ring ? this.ring(x, z, r * 0.98, { color: C.line }) : null;
    return this.handle(g, [m], { top: 1.15, R, r });
  }

  /** Many stones that never move, `[x, z, r, seed]`: one draw call per shape. */
  stones(list) {
    for (const seed of new Set(list.map(([, , , seed]) => seed % 9))) {
      const mine = list.filter(([, , , s]) => s % 9 === seed);
      const mesh = new THREE.InstancedMesh(stoneGeo(seed, 1, false), lineMat({ step: 0.085, rim: 0.8 }), mine.length);
      mine.forEach(([x, z, r], i) => mesh.setMatrixAt(i, new THREE.Matrix4().makeScale(r, r, r).setPosition(x, r * 0.28, z)));
      mesh.computeBoundingSphere();
      this.add(mesh);
    }
  }

  /** A terrace. */
  slab(x, y, z, width, height, depth) {
    const m = lineMat({ step: 0.12, k: 0.34, rim: 0.7 });
    const slab = new THREE.Mesh(new THREE.BoxGeometry(width, height, depth), m);
    slab.position.set(x, y, z);
    const lip = new THREE.LineSegments(
      new THREE.EdgesGeometry(slab.geometry),
      new THREE.LineBasicMaterial({ color: C.line.clone().multiplyScalar(0.7) }),
    );
    // Its sand is raked across the way.
    const sand = new THREE.Mesh(
      new THREE.PlaneGeometry(width - 0.06, depth - 0.06).rotateX(-Math.PI / 2),
      lineMat({ step: 0.3, k: 0.2, rim: 0, axis: V(0, 0, 1) }),
    );
    sand.position.y = height / 2 + 0.004;
    slab.add(lip, sand);
    this.add(slab);
    return slab;
  }

  /** The flat stones of a path, in one draw call per shape. */
  steps(list) {
    const seeds = 4;
    return Array.from({ length: seeds }, (_, seed) => {
      const mine = list.filter((_, i) => i % seeds === seed);
      const mesh = new THREE.InstancedMesh(stoneGeo(seed * 2, 0.2, true), lineMat({ step: 0.05, rim: 0.8 }), mine.length);
      const turn = new THREE.Quaternion();
      mine.forEach(({ x, z, r }, i) => {
        turn.setFromAxisAngle(V(0, 1, 0), hash(i, seed) * 6.28);
        mesh.setMatrixAt(i, new THREE.Matrix4().compose(V(x, r * 0.05, z), turn, V(r, r, r)));
      });
      mesh.material.uniforms.gl.value.copy(C.ivory).multiplyScalar(0.12);
      mesh.computeBoundingSphere();
      return this.add(mesh);
    });
  }

  /** A basin: a buffer. `fill` sets its level, from 0 to 1. */
  basin(x, z, r = 0.8, { h = r * 0.54, fill = 0.8, ring = true, ghost = false } = {}) {
    const G = new THREE.Group();
    G.position.set(x, 0, z);
    this.add(G);
    const big = r > 1.1;
    const m = lineMat({ step: big ? 0.1 : 0.085, k: 0.45, rim: 1, side: THREE.DoubleSide, ghost, thru: 1 });
    const profile = [
      [0, 0.05],
      [0.7, 0.06],
      [0.86, 0.3],
      [0.9, 1],
      [1, 1.03],
      [1.06, 0.92],
      [1, 0.25],
      [0.88, 0],
    ];
    const bowl = geo(
      `basin${r}:${h}`,
      () =>
        new THREE.LatheGeometry(
          profile.map(a => new THREE.Vector2(a[0] * r, a[1] * h)),
          56,
        ),
    );
    G.add(new THREE.Mesh(bowl, m));
    const lip = new THREE.Mesh(
      geo(`lip${r}`, () => new THREE.TorusGeometry(r * 0.985, big ? 0.014 : 0.01, 5, 72)),
      glowMat(C.line, 1),
    );
    lip.rotation.x = Math.PI / 2;
    lip.position.y = h * 1.025;
    lip.visible = !ghost;
    lip.width = big ? 0.014 : 0.01;
    G.add(lip);
    const wet = waterMat();
    wet.uniforms.r.value = r * 0.9;
    wet.uniforms.big.value = big ? 1 : 0;
    wet.uniforms.hit.value.set(big ? 0.42 : 0.1, big ? 0 : 0.05);
    const water = new THREE.Mesh(
      geo(`disc${r}`, () => new THREE.CircleGeometry(r * 0.9, 48)),
      wet,
    );
    water.rotation.x = -Math.PI / 2;
    G.add(water);
    const R = ring ? this.ring(x, z, r, { outer: r * (big ? 2.05 : 1.62), fall: big ? 0.62 : 1.05 }) : null;
    const H = this.handle(G, [m], {
      top: h * 1.05,
      R,
      r,
      h,
      fill(v) {
        v = clamp(v);
        water.visible = v > 0.02;
        water.position.y = h * (0.1 + 0.85 * v);
        m.uniforms.lamp.value.set(G.position.x, h * v + 0.35, G.position.z);
        m.uniforms.lampK.value = v * (big ? 1.1 : 0.55);
        m.uniforms.k.value = 0.36 + 0.2 * v;
        lip.material.color.copy(C.line).lerp(C.bg, 0.42 - 0.3 * v);
        if (R) R.glow = v * (big ? 0.3 : 0.11);
        return H;
      },
      /** Where the water is hit, and how hard. */
      hit(dx, dz, act = 1) {
        wet.uniforms.hit.value.set(dx, -dz);
        wet.uniforms.act.value = act;
        return H;
      },
    });
    return H.fill(fill);
  }

  /** The bamboo of a sōzu: back pressure. (x, z) is where its mouth pours. */
  bamboo(x, z, { len = 6, y = 2.55, landY = 0.67, rot = 0, s = 1 } = {}) {
    const G = new THREE.Group();
    const T = new THREE.Group();
    const r = 0.3;
    this.add(G);
    G.add(T);
    const wood = lineMat({ step: 0.16, k: 0.3, rim: 1.25, side: THREE.DoubleSide });
    const tube = geo(`bamboo${len}`, () => {
      const g = new THREE.CylinderGeometry(r, r * 0.97, len, 32, 40, true);
      const p = g.attributes.position;
      for (let i = 0; i < p.count; i++) {
        let Y = p.getY(i);
        const X = p.getX(i);
        if (Y > len / 2 - 0.001) Y += X * 1.9; // the cut of the mouth
        const knot = Math.abs((((Y + len / 2) / 1.28) % 1) - 0.5) > 0.46 ? 1.07 : 1;
        p.setXYZ(i, X * knot, Y, p.getZ(i) * knot);
      }
      g.computeVertexNormals();
      return g;
    });
    const body = new THREE.Mesh(tube, wood);
    body.rotation.z = Math.PI / 2;
    body.position.x = -0.55;
    const rims = geo(`bambooRims${len}`, () => {
      const mouth = Array.from({ length: 40 }, (_, i) => {
        const a = (i / 40) * Math.PI * 2;
        const X = Math.cos(a) * r;
        return V(-(len / 2 + X * 1.9), X, Math.sin(a) * r);
      });
      const parts = [[new THREE.TubeGeometry(curve(mouth, true), 60, 0.014, 5, true)]];
      for (let i = 0; i < Math.floor(len / 1.28); i++)
        parts.push([new THREE.TorusGeometry(r * 1.05, 0.016, 5, 36), placed(len / 2 - 0.62 - i * 1.28, 0, 0, 0, Math.PI / 2)]);
      return fuse(parts);
    });
    const lit = new THREE.Mesh(rims, glowMat(C.line, 1.1));
    lit.position.x = -0.55;
    T.add(body, lit);
    T.position.y = y;
    const posts = geo('bambooPosts', () =>
      fuse([
        ...[-1, 1].map(q => [new THREE.CylinderGeometry(0.085, 0.1, 3.1, 14), placed(0, 1.5, q * 0.52)]),
        [new THREE.CylinderGeometry(0.035, 0.035, 1.3, 8), placed(0, 2.55, 0, Math.PI / 2)],
      ]),
    );
    G.add(new THREE.Mesh(posts, wood));

    const [REST, POUR] = [-0.2, 0.3];
    const mouthAt = a => {
      const [X, Y] = [-(len / 2 + r * 0.9) - 0.55, -r * 0.55];
      return [X * Math.cos(a) - Y * Math.sin(a), y + X * Math.sin(a) + Y * Math.cos(a)];
    };
    const [mx, my] = mouthAt(POUR);
    const land = mx + 0.17;
    const fall = new THREE.CatmullRomCurve3(
      Array.from({ length: 21 }, (_, i) => {
        const u = i / 20;
        return V(lerp(mx + 0.35, land, 1 - (1 - u) ** 2.1), my + 0.05 - (my - landY / s) * u * u * 0.98, 0);
      }),
    );
    const sheet = new THREE.TubeGeometry(fall, 40, 0.17, 14, false);
    {
      const p = sheet.attributes.position;
      for (let i = 0; i <= 40; i++) {
        const c = fall.getPointAt(i / 40);
        const k = 1 - (0.45 * i) / 40;
        for (let j = 0; j <= 14; j++) {
          const q = i * 15 + j;
          p.setXYZ(q, c.x + (p.getX(q) - c.x) * k, c.y + (p.getY(q) - c.y) * k, c.z + (p.getZ(q) - c.z) * k * 1.5);
        }
      }
      sheet.computeVertexNormals();
    }
    const wet = new THREE.ShaderMaterial({
      transparent: true,
      depthWrite: false,
      uniforms: { t: TIME, aqua: { value: C.aqua }, head: { value: 1 }, tail: { value: 0 } },
      vertexShader: `varying vec3 n,w;varying vec2 u_;void main(){u_=uv;vec4 p=modelMatrix*vec4(position,1.);w=p.xyz;n=normalize(mat3(modelMatrix)*normal);gl_Position=projectionMatrix*viewMatrix*p;}`,
      fragmentShader: `varying vec3 n,w;varying vec2 u_;uniform float t,head,tail;uniform vec3 aqua;${NOISE}
      void main(){float e=n2(vec2(u_.y*9.,t*4.))*.18;if(u_.x>head*1.2-e||u_.x<tail*1.2-.2+e)discard;vec3 V=normalize(cameraPosition-w);
        float f=pow(1.-abs(dot(normalize(n),V)),1.4);float st=n2(vec2(u_.y*26.,u_.x*7.-t*3.));
        vec3 c=aqua*(.55+.6*st)+vec3(.8,1.,1.)*(f*.9+pow(st,5.)*1.2);gl_FragColor=vec4(c,.72+.28*f);}`,
    });
    const pour = new THREE.Mesh(sheet, wet);
    G.add(pour);
    G.rotation.y = rot;
    G.scale.setScalar(s);
    G.position.set(x - land * s * Math.cos(rot), 0, z + land * s * Math.sin(rot));
    const H = this.handle(G, [wood], {
      top: 4.4,
      /** 0: its mouth is up and it fills. 1: it pours. */
      tilt(v) {
        T.rotation.z = lerp(REST, POUR, v);
        return H;
      },
      stream(head, tail = 0) {
        wet.uniforms.head.value = head;
        wet.uniforms.tail.value = tail;
        pour.visible = head > 0.001 && tail < 0.999;
        return H;
      },
      /** Fills, tips, pours, comes back and knocks. Returns `{pour, u}`. */
      cycle(t, period = 7, start = 0) {
        const u = ((((t - start) % period) + period) % period) / period;
        const v = ss(u, 0.42, 0.5) - ss(u, 0.78, 0.84);
        const knock = u > 0.84 ? Math.sin((u - 0.84) * 160) * Math.exp(-(u - 0.84) * 60) * 0.05 : 0;
        H.tilt(v + knock).stream(ss(u, 0.48, 0.56), ss(u, 0.74, 0.82));
        return { pour: ss(u, 0.53, 0.58) * (1 - ss(u, 0.78, 0.84)), u };
      },
    });
    return H.tilt(0).stream(0);
  }

  /** A gate: a check. One goes through it along +x when `rot` is 0. */
  gate(x, z, { rot = 0, w = 2.24, h = 3, s = 1, y = 0, ghost = false, color = C.line, curtain = 0.35 } = {}) {
    const G = new THREE.Group();
    G.position.set(x, y, z);
    G.rotation.y = rot;
    G.scale.setScalar(s);
    this.add(G);
    const m = lineMat({ step: 0.14, k: 0.34, rim: 1.3, ghost, c: color });
    G.add(new THREE.Mesh(gateGeo(w, h), m));
    const edge = new THREE.Mesh(gateEdgeGeo(w, h), glowMat(color, 1));
    edge.visible = !ghost;
    G.add(edge);
    const cloth = new THREE.ShaderMaterial({
      transparent: true,
      depthWrite: false,
      side: THREE.DoubleSide,
      uniforms: { c: { value: color.clone() }, v: { value: curtain }, t: TIME },
      vertexShader: `varying vec2 u_;void main(){u_=uv;gl_Position=projectionMatrix*modelViewMatrix*vec4(position,1.);}`,
      fragmentShader: `varying vec2 u_;uniform vec3 c;uniform float v,t;void main(){float l=smoothstep(.92-.25*v,1.,abs(fract(u_.y*16.)-.5)*2.);float e=smoothstep(0.,.05,u_.x)*smoothstep(0.,.05,1.-u_.x);float sw=pow(max(0.,sin(u_.y*3.-t*1.6)),20.)*.25;gl_FragColor=vec4(c,(.05+.16*v+.85*l*(1.-u_.y*.6)+sw)*e*v);}`,
    });
    const veil = new THREE.Mesh(
      geo(`veil${w}:${h}`, () => new THREE.PlaneGeometry(w * 0.94, h * 0.8)),
      cloth,
    );
    veil.rotation.y = Math.PI / 2;
    veil.position.y = h * 0.4;
    G.add(veil);
    const H = this.handle(G, [m], {
      top: h * 1.12,
      /** A curtain of light: 0 open, 1 closed. */
      curtain(v, c) {
        cloth.uniforms.v.value = v;
        veil.visible = v > 0.003;
        if (c) cloth.uniforms.c.value.copy(c);
        return H;
      },
      tint(c, k = 1) {
        edge.material.color.copy(c).multiplyScalar(k);
        return H;
      },
    });
    return H.curtain(curtain);
  }

  /** A stone lantern: a backend. `on` lights it, from 0 to 1. */
  lantern(x, z, { s = 1, y = 0, rot = 0, ghost = false, color = C.lume, on = 1, ring = true } = {}) {
    const G = new THREE.Group();
    G.position.set(x, y, z);
    G.rotation.y = rot;
    G.scale.setScalar(s);
    this.add(G);
    const m = lineMat({ step: 0.07, k: 0.42, rim: 1.1, ghost, lampC: color });
    G.add(new THREE.Mesh(lanternGeo(), m));
    const fire = new THREE.ShaderMaterial({
      transparent: true,
      uniforms: { c: { value: color.clone() }, v: { value: on }, t: TIME, gh: { value: ghost ? 1 : 0 } },
      vertexShader: `varying vec3 l;void main(){l=position;gl_Position=projectionMatrix*modelViewMatrix*vec4(position,1.);}`,
      fragmentShader: `varying vec3 l;uniform vec3 c;uniform float v,t,gh;void main(){float a=atan(l.z,l.x)*3./3.14159;float f=abs(fract(a+.5)-.5)*2.;float bar=smoothstep(.10,.14,f)*smoothstep(.04,.08,abs(l.y));float k=.16+v*(1.15-.8*abs(l.y)*2.2+.05*sin(t*3.+a));gl_FragColor=vec4(c*k*(.18+.82*bar),mix(1.,.5,gh));}`,
    });
    const box = new THREE.Mesh(
      geo('lanternBox', () => new THREE.CylinderGeometry(0.235, 0.235, 0.36, 6, 1, true)),
      fire,
    );
    box.position.y = 1.27;
    box.rotation.y = Math.PI / 6;
    G.add(box);
    const R = ring ? this.ring(x, z, 0.42 * s, { outer: 1.05 * s, color, fall: 1.15 / s }) : null;
    const H = this.handle(G, [m], {
      top: 2.05,
      R,
      on(v, c) {
        fire.uniforms.v.value = v;
        if (c) {
          fire.uniforms.c.value.copy(c);
          m.uniforms.lampC.value.copy(c);
        }
        m.uniforms.lamp.value.set(0, 1.27, 0).applyMatrix4(G.matrixWorld);
        m.uniforms.lampK.value = v * 1.3;
        m.uniforms.dim.value = 0.45 + 0.55 * v;
        if (R) R.glow = v * 0.22;
        return H;
      },
    });
    G.updateWorldMatrix(true, false);
    return H.on(on);
  }

  /** `n` drops. A drop that was never set is not visible. */
  drops(n, { color = C.aqua, k = 0.9 } = {}) {
    const g = new THREE.InstancedBufferGeometry().copy(geo('drop', () => new THREE.SphereGeometry(1, 18, 12)));
    const tint = new THREE.InstancedBufferAttribute(new Float32Array(n * 4), 4);
    tint.setUsage(THREE.DynamicDrawUsage);
    g.setAttribute('ic', tint);
    const mesh = new THREE.InstancedMesh(g, dropMat(), n);
    mesh.frustumCulled = false;
    mesh.instanceMatrix.setUsage(THREE.DynamicDrawUsage);
    mesh.instanceMatrix.array.fill(0);
    const M = new THREE.Matrix4();
    const base = color.clone().multiplyScalar(k);
    const changed = () => {
      mesh.instanceMatrix.needsUpdate = true;
      tint.needsUpdate = true;
    };
    this.add(mesh);
    // Without a drop to show, the mesh costs no draw call.
    const shown = new Uint8Array(n);
    let alive = 0;
    mesh.visible = false;
    const count = (i, on) => {
      alive += on - shown[i];
      shown[i] = on;
      mesh.visible = alive > 0;
    };
    return Object.assign(mesh, {
      set(i, x, y, z, r = 0.13, c = base, a = 1) {
        count(i, 1);
        M.makeScale(r, r * 1.04, r).setPosition(x, y, z);
        mesh.setMatrixAt(i, M);
        tint.setXYZW(i, c.r, c.g, c.b, a);
        changed();
      },
      hide(i) {
        if (!shown[i]) return;
        count(i, 0);
        M.makeScale(0, 0, 0);
        mesh.setMatrixAt(i, M);
        tint.setW(i, 0);
        changed();
      },
      hideAll() {
        for (let i = 0; i < n; i++) this.hide(i);
        return mesh;
      },
    });
  }

  /** Something that moves and leaves a trail behind it. */
  mover({ color = C.aqua, r = 0.16, k = 1.1, tail = 10, gap = 0.045, halo = false } = {}) {
    const drops = this.drops(tail + 1, { color, k });
    const c = color.clone().multiplyScalar(k);
    let circle = null;
    if (halo) {
      circle = new THREE.Mesh(
        geo('halo', () => new THREE.TorusGeometry(1, 0.025, 6, 60)),
        new THREE.MeshBasicMaterial({ color: C.ivory, transparent: true, opacity: 0.85 }),
      );
      this.add(circle);
      this.shared.facing.push(circle);
    }
    const past = [];
    const at = V(0, -99, 0);
    return {
      at,
      /** Is at `p`, `a` being how visible it is. `null`: nowhere. */
      go(p, t, a = 1, radius = r) {
        const shown = p && a > 0.01;
        if (!shown) past.length = 0;
        else {
          at.copy(p);
          past.unshift([t, p.clone()]);
        }
        // The trail is where it was, `gap` seconds apart.
        let j = 0;
        for (let i = 0; i <= tail; i++) {
          while (j < past.length - 1 && past[j][0] > t - i * gap) j++;
          const u = 1 - i / (tail + 1);
          const q = past[j]?.[1];
          if (!q || (i && q.distanceTo(p) < 0.02)) drops.hide(i);
          else drops.set(i, q.x, q.y, q.z, radius * (i ? 0.62 * u : 1), c, a * (i ? 0.5 * u * u : 1));
        }
        past.length = Math.min(past.length, j + 2);
        if (circle) {
          circle.visible = !!shown;
          circle.position.copy(at);
          circle.scale.setScalar(radius * 1.8);
          circle.material.opacity = 0.85 * a;
        }
      },
    };
  }
  /** The request of the visitor. */
  hero(o = {}) {
    return this.mover({ color: new THREE.Color('#fff6e2'), k: 1.7, r: 0.2, halo: true, tail: 8, ...o });
  }
  /** An order that changes the configuration. */
  ember(o = {}) {
    return this.mover({ color: C.verm, k: 1.9, r: 0.15, tail: 14, ...o });
  }

  /** A thin current along points. */
  stream(points, { r = 0.03, ...o } = {}) {
    const path = points.getPointAt ? points : curve(points);
    const len = path.getLength();
    const m = streamMat(o, len);
    const q = new THREE.Mesh(new THREE.TubeGeometry(path, Math.max(16, Math.min(160, Math.round(len * 5))), r, 6, false), m);
    this.add(q);
    const set = (name, v) => {
      m.uniforms[name].value = v;
      return q;
    };
    return Object.assign(q, {
      curve: path,
      len,
      width: r,
      head(v) {
        q.visible = v > 0.001;
        return set('head', v);
      },
      tail: v => set('tail', v),
      flow: v => set('flow', v),
      op(v) {
        q.visible = v > 0.004;
        return set('op', v);
      },
      color(c, k = 1) {
        m.uniforms.c.value.copy(c).multiplyScalar(k);
        return q;
      },
    });
  }
  /** A thin line, without movement. */
  line(points, o = {}) {
    return this.stream(points, { r: 0.012, color: C.line, flow: 0, base: 0.8, ...o });
  }

  /** A river: a ribbon of water on the ground. */
  river(points, { w = 1.2, y = 0.02, ...o } = {}) {
    const path = curve(points.map(([x, z]) => V(x, y, z)));
    const len = path.getLength();
    const N = Math.max(30, Math.round(len * 2.5));
    const [position, uv, index] = [[], [], []];
    for (let i = 0; i <= N; i++) {
      const p = path.getPointAt(i / N);
      const s = path
        .getTangentAt(i / N)
        .cross(V(0, 1, 0))
        .normalize()
        .multiplyScalar(w / 2);
      position.push(p.x + s.x, p.y, p.z + s.z, p.x - s.x, p.y, p.z - s.z);
      uv.push(i / N, 0, i / N, 1);
      if (i < N) index.push(i * 2, i * 2 + 1, i * 2 + 2, i * 2 + 1, i * 2 + 3, i * 2 + 2);
    }
    const g = new THREE.BufferGeometry();
    g.setAttribute('position', new THREE.Float32BufferAttribute(position, 3));
    g.setAttribute('uv', new THREE.Float32BufferAttribute(uv, 2));
    g.setIndex(index);
    const m = riverMat({ w, ...o }, len);
    const q = new THREE.Mesh(g, m);
    q.renderOrder = -1;
    this.add(q);
    return Object.assign(q, {
      curve: path,
      len,
      speed(v) {
        m.uniforms.sp.value = v;
        return q;
      },
      op(v) {
        m.uniforms.op.value = v;
        return q;
      },
    });
  }

  /** A cloud of points. `at(i, random)` gives `[x, y, z, size]`. */
  points(n, at, { size = 0.05, color = '#9fd8c4', op = 0.5, move = 0 } = {}) {
    const [a, s, dl] = [new Float32Array(n * 3), new Float32Array(n), new Float32Array(n)];
    const r = rng(n);
    for (let i = 0; i < n; i++) {
      const [x, y, z, k = 1] = at(i, r);
      a.set([x, y, z], i * 3);
      s[i] = k;
      dl[i] = r();
    }
    const g = new THREE.BufferGeometry();
    g.setAttribute('position', new THREE.BufferAttribute(a, 3));
    g.setAttribute('s', new THREE.BufferAttribute(s, 1));
    g.setAttribute('dl', new THREE.BufferAttribute(dl, 1));
    const m = pointMat({ color, op, move });
    const q = new THREE.Points(g, m);
    q.frustumCulled = false;
    this.add(q);
    this.shared.points.push([m, size]);
    return Object.assign(q, {
      op(v) {
        m.uniforms.op.value = v;
        q.visible = v > 0.003;
        return q;
      },
      /** How big point `i` is, 0 for none. */
      size(i, v) {
        if (s[i] === v) return;
        s[i] = v;
        g.attributes.s.needsUpdate = true;
      },
    });
  }

  /** A crystal: the core without input nor output. `open` parts its floors. */
  crystal(x, y, z, { s = 1, floors = 1, ghost = false, color = C.lume } = {}) {
    const G = new THREE.Group();
    G.position.set(x, y, z);
    G.scale.setScalar(s);
    this.add(G);
    const P = [
      [0, -1.5],
      [0.62, -0.62],
      [0.78, 0.1],
      [0.5, 0.95],
      [0, 1.45],
    ];
    const radius = Y => {
      for (let i = 0; i < 4; i++)
        if (Y <= P[i + 1][1]) return lerp(P[i][0], P[i + 1][0], (Y - P[i][1]) / (P[i + 1][1] - P[i][1]));
      return 0;
    };
    const mats = [];
    const parts = [];
    for (let f = 0; f < floors; f++) {
      const [y0, y1] = [lerp(-1.5, 1.45, f / floors), lerp(-1.5, 1.45, (f + 1) / floors)];
      const between = P.map(p => p[1]).filter(v => v > y0 + 0.01 && v < y1 - 0.01);
      const outline = [y0, ...between, y1].map(Y => new THREE.Vector2(radius(Y), Y));
      if (outline[0].x > 0) outline.unshift(new THREE.Vector2(0, y0));
      if (outline.at(-1).x > 0) outline.push(new THREE.Vector2(0, y1));
      const g = new THREE.LatheGeometry(outline, 6).toNonIndexed();
      g.computeVertexNormals();
      const m = lineMat({ step: 0.09, k: 0.3, rim: 1.5, ghost, c: color, side: THREE.DoubleSide });
      m.transparent = true;
      m.uniforms.op.value = 0.82;
      mats.push(m);
      const part = new THREE.Group();
      const edges = new THREE.LineBasicMaterial({
        color: color.clone().multiplyScalar(1.1),
        transparent: true,
        opacity: ghost ? 0.5 : 1,
      });
      part.add(new THREE.Mesh(g, m), new THREE.LineSegments(new THREE.EdgesGeometry(g, 12), edges));
      G.add(part);
      parts.push(part);
    }
    const core = new THREE.Mesh(
      geo('crystalCore', () => new THREE.SphereGeometry(0.2, 14, 10)),
      glowMat(color, 1.5),
    );
    core.visible = !ghost;
    G.add(core);
    const H = this.handle(G, mats, {
      top: 3,
      parts,
      open(v, gap = 0.55) {
        parts.forEach((p, i) => (p.position.y = (i - (floors - 1) / 2) * gap * v));
        core.visible = !ghost && v < 0.05;
        return H;
      },
    });
    return H;
  }

  /** A word written in the garden, `h` being the height of its letters. */
  word(
    text,
    { at = [0, 1, 0], h = 0.5, color = C.pale, rot = [0, 0, 0], font = 'Shizuku', weight = 500, align = 'center' } = {},
  ) {
    const px = 96;
    const canvas = document.createElement('canvas');
    const g = canvas.getContext('2d');
    const face = `${weight} ${px}px ${font}, sans-serif`;
    g.font = face;
    canvas.width = Math.ceil(g.measureText(text).width) + 32;
    canvas.height = px * 1.5;
    g.font = face;
    g.fillStyle = '#fff';
    g.textBaseline = 'middle';
    g.fillText(text, 16, px * 0.78);
    const map = new THREE.CanvasTexture(canvas);
    map.anisotropy = 8;
    map.colorSpace = THREE.SRGBColorSpace;
    const m = new THREE.MeshBasicMaterial({
      map,
      transparent: true,
      depthWrite: false,
      color: color.clone(),
      side: THREE.DoubleSide,
    });
    const H = (h * 1.5) / 0.74;
    const W = (H * canvas.width) / canvas.height;
    const q = new THREE.Mesh(new THREE.PlaneGeometry(W, H), m);
    if (align !== 'center') q.geometry.translate(align === 'left' ? W / 2 : -W / 2, 0, 0);
    q.position.set(...at);
    q.rotation.set(...rot);
    this.add(q);
    return Object.assign(q, {
      op(v) {
        m.opacity = v;
        q.visible = v > 0.004;
        return q;
      },
      color(c, k = 1) {
        m.color.copy(c).multiplyScalar(k);
        return q;
      },
    });
  }

  /** A panel in the garden. `draw(g, W, H, state)` paints it on a canvas, only
   *  when the state given to `show` changes. */
  board({
    at = [0, 3, 0],
    w = 8,
    h = 4.5,
    px = 800,
    rot = [0, 0, 0],
    draw,
    background = 'rgba(4,24,30,.86)',
    frame = true,
  } = {}) {
    const canvas = document.createElement('canvas');
    canvas.width = px;
    canvas.height = Math.round((px * h) / w);
    const g = canvas.getContext('2d');
    const map = new THREE.CanvasTexture(canvas);
    map.anisotropy = 8;
    map.colorSpace = THREE.SRGBColorSpace;
    const m = new THREE.MeshBasicMaterial({ map, transparent: true, depthWrite: false, side: THREE.DoubleSide });
    const q = new THREE.Mesh(new THREE.PlaneGeometry(w, h), m);
    q.position.set(...at);
    q.rotation.set(...rot);
    q.renderOrder = 3;
    this.add(q);
    let last;
    return Object.assign(q, {
      op(v) {
        m.opacity = v;
        q.visible = v > 0.004;
        return q;
      },
      show(state) {
        const key = JSON.stringify(state);
        if (key === last) return q;
        last = key;
        g.save();
        g.clearRect(0, 0, canvas.width, canvas.height);
        if (background) {
          g.fillStyle = background;
          g.beginPath();
          g.roundRect(3, 3, canvas.width - 6, canvas.height - 6, 14);
          g.fill();
          if (frame) {
            g.strokeStyle = 'rgba(143,201,177,.55)';
            g.lineWidth = 3;
            g.stroke();
          }
        }
        draw(g, canvas.width, canvas.height, state);
        g.restore();
        map.needsUpdate = true;
        return q;
      },
    });
  }

  /** A name beside an object. `ui.js` draws it over the picture. */
  label({ at, title = '', text = '', code = false, side = 'mid' }) {
    const l = {
      at: at.isVector3 ? at : V(...at),
      title,
      text,
      code,
      side,
      shown: 0,
      into: this.into,
      say(a, b = '') {
        l.title = a;
        l.text = b;
        return l;
      },
      show(v) {
        l.shown = v;
        return l;
      },
    };
    this.shared.labels.push(l);
    return l;
  }

  /** What would be smaller than a pixel or two is not drawn: from the hill,
   *  the garden holds hundreds of such things. A layer does it, because
   *  `visible` belongs to the places. */
  #skip(camera) {
    const scale = VIEW.height / 2 / Math.tan((camera.fov * Math.PI) / 360);
    const at = V(0, 0, 0);
    this.root.traverse(o => {
      if (!(o.isMesh || o.isLine) || !o.frustumCulled) return;
      const g = o.geometry;
      if (!g.boundingSphere) g.computeBoundingSphere();
      const { center, radius } = g.boundingSphere;
      const far = at.copy(center).applyMatrix4(o.matrixWorld).distanceTo(camera.position);
      // A thin line is as big as it is long: its width tells.
      const [size, least] = o.width ? [o.width * 2, 0.45] : [radius * o.matrixWorld.getMaxScaleOnAxis(), 3];
      const near = o.width ? Math.max(1, far - radius) : Math.max(1, far);
      o.layers.set((size * scale) / near < least ? 1 : 0);
    });
  }

  /** Once per frame, before the picture is drawn. */
  tick(t, camera) {
    TIME.value = t + 40;
    const { rings, facing, points } = this.shared;
    for (const [m, size] of points) m.uniforms.z.value = ((size * VIEW.height) / Math.tan((camera.fov * Math.PI) / 360)) * 0.3057;
    for (const f of facing) f.quaternion.copy(camera.quaternion);

    if (this.ticks++ % 12 === 0) this.#skip(camera);

    // The sand draws a few circles only: those near the visitor.
    const { x, z } = camera.position;
    const near = rings
      .filter(r => r.into.visible && r.r > 0)
      .map(r => [Math.hypot(r.x - x, r.z - z) - r.outer, r])
      .sort((a, b) => a[0] - b[0])
      .slice(0, this.maxRings);
    const { nr, ra, rb } = this.sand.uniforms;
    nr.value = near.length;
    near.forEach(([distance, r], i) => {
      const k = r.glow * (1 - ss(distance, 30, 60));
      ra.value[i].set(r.x, r.z, r.r, r.outer);
      rb.value[i].set(r.color.r * k, r.color.g * k, r.color.b * k, r.fall);
    });
  }
}
