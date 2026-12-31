// The sound of the garden. Nothing is recorded: water, wood and bells are
// synthesised, and the film on Sōzu has the same ones.

export class Sound {
  constructor() {
    this.on = false;
  }

  #start() {
    if (this.audio) return void this.audio.resume();
    const audio = (this.audio = new (window.AudioContext || window.webkitAudioContext)());
    const rate = audio.sampleRate;
    this.master = audio.createGain();
    this.master.gain.value = 0;
    this.master.connect(audio.createDynamicsCompressor()).connect(audio.destination);

    this.noise = audio.createBuffer(2, rate * 4, rate);
    for (let c = 0; c < 2; c++) {
      const d = this.noise.getChannelData(c);
      let last = 0;
      for (let i = 0; i < d.length; i++) d[i] = (last = last * 0.97 + (Math.random() * 2 - 1) * 0.03) * 6;
      // The end runs into the start: the loop is not heard.
      for (let i = 0; i < 4000; i++) d[i] = d[i] * (i / 4000) + d[d.length - 4000 + i] * (1 - i / 4000);
    }
    // The echo of a quiet valley.
    const echo = audio.createBuffer(2, rate * 2.8, rate);
    for (let c = 0; c < 2; c++) {
      const d = echo.getChannelData(c);
      for (let i = 0; i < d.length; i++) d[i] = (Math.random() * 2 - 1) * (1 - i / d.length) ** 3.2;
    }
    this.echo = audio.createConvolver();
    this.echo.buffer = echo;
    const far = audio.createGain();
    far.gain.value = 0.3;
    this.echo.connect(far).connect(this.master);

    for (const water of [
      [620, 0.8, 0.055, 0.07, -0.3],
      [1500, 1.6, 0.03, 0.13, 0.4],
      [260, 0.6, 0.045, 0.05, 0],
    ])
      this.#water(...water);
    for (const pad of [
      [110, 0.05, 0.031],
      [164.8, 0.032, 0.043],
      [246.9, 0.018, 0.057],
      [329.6, 0.01, 0.071],
    ])
      this.#pad(...pad);
  }

  #gain(value) {
    const g = this.audio.createGain();
    g.gain.value = value;
    return g;
  }
  #slow(frequency, depth, param) {
    const o = this.audio.createOscillator();
    o.frequency.value = frequency;
    o.connect(this.#gain(depth)).connect(param);
    o.start();
  }
  #water(frequency, q, volume, wave, side) {
    const { audio } = this;
    const source = audio.createBufferSource();
    source.buffer = this.noise;
    source.loop = true;
    const band = audio.createBiquadFilter();
    band.type = 'bandpass';
    band.frequency.value = frequency;
    band.Q.value = q;
    this.#slow(wave, frequency * 0.28, band.frequency);
    const pan = audio.createStereoPanner();
    pan.pan.value = side;
    const g = this.#gain(volume);
    source.connect(band).connect(g).connect(pan).connect(this.master);
    g.connect(this.echo);
    source.start(0, Math.random() * 3);
  }
  #pad(frequency, volume, wave) {
    const o = this.audio.createOscillator();
    o.frequency.value = frequency;
    const g = this.#gain(volume);
    this.#slow(wave, volume * 0.7, g.gain);
    o.connect(g).connect(this.echo);
    o.start();
  }

  set(on) {
    this.on = on;
    if (on) this.#start();
    if (this.audio) this.master.gain.setTargetAtTime(on ? 0.85 : 0, this.audio.currentTime, 0.25);
  }

  #tone(from, to, length, volume, type = 'sine', after = 0) {
    const { audio } = this;
    const at = audio.currentTime + after;
    const o = audio.createOscillator();
    const g = audio.createGain();
    o.type = type;
    o.frequency.setValueAtTime(from, at);
    o.frequency.exponentialRampToValueAtTime(to, at + length * 0.6);
    g.gain.setValueAtTime(0, at);
    g.gain.linearRampToValueAtTime(volume, at + 0.006);
    g.gain.exponentialRampToValueAtTime(0.0004, at + length);
    o.connect(g);
    g.connect(this.master);
    g.connect(this.echo);
    o.start(at);
    o.stop(at + length + 0.05);
  }
  #burst(frequency, q, length, volume, after = 0) {
    const { audio } = this;
    const at = audio.currentTime + after;
    const source = audio.createBufferSource();
    source.buffer = this.noise;
    const band = audio.createBiquadFilter();
    band.type = 'bandpass';
    band.frequency.value = frequency;
    band.Q.value = q;
    const g = audio.createGain();
    g.gain.setValueAtTime(volume, at);
    g.gain.exponentialRampToValueAtTime(0.0004, at + length);
    source.connect(band).connect(g);
    g.connect(this.master);
    g.connect(this.echo);
    source.start(at, Math.random() * 3, length + 0.05);
  }

  /** `tok` wood on stone, `drop`, `order` of configuration, `chime` it worked,
   *  `stop` refused, `rise` something appears, `page` something is written. */
  play(name) {
    if (!this.on || !this.audio) return;
    const near = () => 0.96 + Math.random() * 0.08;
    if (name === 'tok') {
      this.#burst(820, 9, 0.1, 2.6);
      this.#burst(1900, 12, 0.05, 1.4);
      this.#tone(410 * near(), 330, 0.16, 0.3, 'triangle');
      this.#tone(196, 170, 0.22, 0.14);
    } else if (name === 'drop') {
      const f = 900 * near();
      this.#tone(f, f * 1.9, 0.13, 0.26);
      this.#tone(f * 1.5, f * 2.6, 0.08, 0.07, 'sine', 0.03);
    } else if (name === 'order') {
      const f = 440 * near();
      this.#tone(f, f * 0.995, 0.5, 0.19, 'triangle');
      this.#tone(f * 1.5, f * 1.49, 0.4, 0.08);
    } else if (name === 'chime') {
      [659, 988, 1319].forEach((f, i) => this.#tone(f, f * 0.999, 1.6 - i * 0.3, 0.12 / (i + 1), 'sine', i * 0.05));
    } else if (name === 'stop') {
      this.#tone(150, 92, 0.34, 0.26, 'triangle');
      this.#burst(240, 2, 0.16, 0.9);
    } else if (name === 'rise') {
      this.#tone(220, 330, 1.1, 0.09);
      this.#burst(2600, 1.2, 0.9, 0.22);
    } else if (name === 'page') {
      this.#burst(3400, 3, 0.05, 1.5);
      this.#burst(2500, 3, 0.05, 1.1, 0.07);
    }
  }
}
