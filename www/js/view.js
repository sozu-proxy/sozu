// The picture: the garden, a halo, then a last pass (vignette, and the change
// of scene, where the picture writes itself furrow after furrow).
import * as THREE from 'three';
import { EffectComposer } from 'three/addons/postprocessing/EffectComposer.js';
import { RenderPass } from 'three/addons/postprocessing/RenderPass.js';
import { ShaderPass } from 'three/addons/postprocessing/ShaderPass.js';
import { UnrealBloomPass } from 'three/addons/postprocessing/UnrealBloomPass.js';
import { clamp, lerp, setViewHeight } from './kit.js';

/** What each quality draws, from the lightest. A device that is too slow goes
 *  down one step at a time, and never up again. */
const QUALITY = [
  { ratio: 0.85, samples: 0, bloom: 0, rings: 8 },
  { ratio: 1, samples: 0, bloom: 0.35, rings: 12 },
  { ratio: 1.5, samples: 4, bloom: 0.4, rings: 18 },
  { ratio: 2, samples: 4, bloom: 0.5, rings: 28 },
];

const LAST_PASS = {
  uniforms: { tDiffuse: { value: null }, wipe: { value: 1 }, tm: { value: 0 } },
  vertexShader: `varying vec2 v;void main(){v=uv;gl_Position=projectionMatrix*modelViewMatrix*vec4(position,1.);}`,
  fragmentShader: `varying vec2 v;uniform sampler2D tDiffuse;uniform float wipe,tm;
  float h21(vec2 p){p=fract(p*vec2(123.34,456.21));p+=dot(p,p+45.32);return fract(p.x*p.y);}
  vec3 srgb(vec3 c){return mix(c*12.92,1.055*pow(max(c,vec3(0.)),vec3(.41666))-.055,step(.0031308,c));}
  void main(){vec3 c=texture2D(tDiffuse,v).rgb;vec2 q=v-.5;c*=1.-.82*dot(q,q);
    float row=floor(v.y*96.);float e=wipe*1.12-(v.x*.55+h21(vec2(row,3.))*.40);float show=smoothstep(0.,.05,e);
    float edge=exp(-pow((e-.03)*26.,2.))*step(wipe,.999)*step(.001,wipe);float ln=1.-smoothstep(.2,.5,abs(fract(v.y*96.)-.5));
    c=mix(vec3(.0048,.0188,.0253),c,show)+vec3(.27,.58,.44)*edge*ln*.85;
    c+=(h21(gl_FragCoord.xy+fract(tm)*91.)-.5)*.006;gl_FragColor=vec4(srgb(c),1.);}`,
};

export class View {
  constructor(canvas, { quality, onQuality = () => {} } = {}) {
    this.renderer = new THREE.WebGLRenderer({ canvas, antialias: false, powerPreference: 'high-performance' });
    this.renderer.toneMapping = THREE.NoToneMapping;
    this.renderer.info.autoReset = false;
    this.camera = new THREE.PerspectiveCamera(50, 1, 0.1, 320);
    this.fixed = quality !== undefined;
    const touch = matchMedia('(pointer: coarse)').matches;
    this.onQuality = onQuality;
    this.level = clamp(quality ?? (touch ? 2 : 3), 0, QUALITY.length - 1);
    this.frames = [];
    this.#compose();
  }

  get rings() {
    return QUALITY[this.level].rings;
  }

  #compose() {
    this.composer?.dispose();
    const { samples, bloom } = QUALITY[this.level];
    const target = new THREE.WebGLRenderTarget(16, 9, { type: THREE.HalfFloatType, samples });
    this.composer = new EffectComposer(this.renderer, target);
    this.scene = new RenderPass(new THREE.Scene(), this.camera);
    this.composer.addPass(this.scene);
    this.bloom = null;
    if (bloom) {
      this.bloom = new UnrealBloomPass(new THREE.Vector2(64, 64), 0.42, 0.75, 0.55);
      this.composer.addPass(this.bloom);
    }
    const wipe = this.last?.uniforms.wipe.value ?? 1;
    this.last = new ShaderPass(LAST_PASS);
    this.last.uniforms.wipe.value = wipe;
    this.composer.addPass(this.last);
    if (this.width) this.size(this.width, this.height);
  }

  size(width, height) {
    Object.assign(this, { width, height });
    const { ratio, bloom } = QUALITY[this.level];
    const pixels = Math.min(devicePixelRatio, ratio);
    this.renderer.setPixelRatio(pixels);
    this.renderer.setSize(width, height, false);
    this.composer.setPixelRatio(pixels);
    this.composer.setSize(width, height);
    this.bloom?.setSize(width * pixels * bloom, height * pixels * bloom);
    this.camera.aspect = width / height;
    setViewHeight(height * pixels);
  }

  /** How upright the picture is: 0 a wide screen, 1 a phone held upright. */
  get tall() {
    return clamp((1.4 - this.width / this.height) / 0.75);
  }

  /** Look from `position` along `direction`. `left` and `bottom` are the parts
   *  of the picture that the panel covers: what the visitor looks at is centred
   *  in what is left. */
  aim({ position, direction, fov = 50 }, { left = 0, bottom = 0 } = {}) {
    const { camera } = this;
    camera.fov = lerp(fov, Math.min(fov * 1.36, 74), this.tall);
    camera.position.copy(position);
    camera.lookAt(position.x + direction.x, position.y + direction.y, position.z + direction.z);
    camera.updateProjectionMatrix();
    camera.projectionMatrix.elements[8] -= left;
    camera.projectionMatrix.elements[9] -= bottom;
    camera.projectionMatrixInverse.copy(camera.projectionMatrix).invert();
    camera.updateMatrixWorld();
  }

  draw(garden, t) {
    garden.maxRings = this.rings;
    this.scene.scene = garden.root;
    this.last.uniforms.tm.value = t;
    this.renderer.info.reset();
    this.composer.render(0);
  }

  set wipe(v) {
    this.last.uniforms.wipe.value = v;
  }

  /** Watch how long the pictures take, and lighten them where it is too long. */
  watch(dt) {
    if (dt > 0.25)
      this.frames.length = 0; // back from another tab
    else if (this.frames.push(dt) >= 90) {
      const sorted = this.frames.sort((a, b) => a - b);
      this.fps = 1 / sorted[45];
      const slow = sorted[45] > 1 / 38;
      this.frames = [];
      if (slow && !this.fixed && this.level > 0) {
        this.level--;
        this.#compose();
        this.onQuality(this.level);
      }
    }
  }
}
