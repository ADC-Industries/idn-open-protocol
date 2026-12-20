// A small streaming sample-rate converter (linear interpolation) for a microphone or a
// sound card that doesn't run at 48 kHz. Speech only: no filter beyond the interpolation.

export class Resampler {
  /**
   * @param {number} from the input's rate
   * @param {number} to the output's rate
   */
  constructor(from, to) {
    if (!(from > 0) || !(to > 0)) throw new RangeError('rates are positive');
    this.from = from;
    this.to = to;
    this.step = from / to;
    // The next output sample's time, in input samples from the current input's first
    // (-1 is the last sample of the input before).
    this.pos = 0;
    this.prev = null;
  }

  /** Whether this converter passes samples through unchanged. */
  get same() {
    return this.from === this.to;
  }

  /**
   * The input converted; the position carries over between calls.
   * @param {Float32Array} input
   * @returns {Float32Array}
   */
  process(input) {
    if (this.same) return input;
    const len = input.length;
    if (len === 0) return new Float32Array(0);
    if (this.prev === null) this.prev = input[0];
    const out = new Float32Array(Math.ceil((len + 1) / this.step) + 1);
    let n = 0;
    let pos = this.pos;
    while (pos <= len - 1) {
      const i = Math.floor(pos);
      const f = pos - i;
      const a = i < 0 ? this.prev : input[i];
      out[n++] = f > 0 ? a + (input[i + 1] - a) * f : a;
      pos += this.step;
    }
    this.pos = pos - len;
    this.prev = input[len - 1];
    return out.subarray(0, n);
  }
}

/**
 * Sound made at one rate, pulled at another: for an output that asks for a fixed number
 * of samples each time (an AudioWorklet's 128) from a mix made at 48 kHz.
 */
export class RatePuller {
  /**
   * @param {number} sourceRate the rate the source makes
   * @param {number} outRate the output's rate
   * @param {number} channels planes the source fills
   * @param {(planes: Float32Array[]) => void} source fills each plane with its next samples
   * @param {number} [block] samples pulled from the source at a time
   */
  constructor(sourceRate, outRate, channels, source, block = 480) {
    this.step = sourceRate / outRate;
    this.same = sourceRate === outRate;
    this.channels = channels;
    this.source = source;
    this.blockLen = block;
    this.block = Array.from({ length: channels }, () => new Float32Array(block));
    this.prev = new Float32Array(channels);
    this.len = 0;
    this.pos = 0;
  }

  /** Fills `out`, planes of the output's samples (more planes than the source's repeat its last). */
  pull(out) {
    if (this.same) {
      this.source(out);
      return;
    }
    const n = out[0].length;
    for (let k = 0; k < n; k++) {
      while (this.pos > this.len - 1) {
        if (this.len > 0) {
          for (let c = 0; c < this.channels; c++) this.prev[c] = this.block[c][this.len - 1];
          this.pos -= this.len;
        }
        for (const b of this.block) b.fill(0);
        this.source(this.block);
        this.len = this.blockLen;
      }
      const i = Math.floor(this.pos);
      const f = this.pos - i;
      for (let c = 0; c < out.length; c++) {
        const ch = Math.min(c, this.channels - 1);
        const b = this.block[ch];
        const a = i < 0 ? this.prev[ch] : b[i];
        out[c][k] = f > 0 ? a + (b[i + 1] - a) * f : a;
      }
      this.pos += this.step;
    }
  }
}
