// The single-file worklets (scripts/bundle-worklets.js): made from the sources as they are
// now and run in a stand-in of the worklet's scope; and what the script doesn't know,
// refused rather than bundled wrong.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import vm from 'node:vm';
import { BUNDLES, bundle, masked } from '../scripts/bundle-worklets.js';

const read = (path) => readFileSync(new URL(`../${path}`, import.meta.url), 'utf8');

/** The processors a bundle registers, run as the browser would: with nothing else loaded. */
function processors(text) {
  const found = {};
  const scope = {
    sampleRate: 44100,
    registerProcessor: (name, cls) => {
      found[name] = cls;
    },
    AudioWorkletProcessor: class {
      constructor() {
        this.port = { onmessage: null, postMessage() {} };
      }
    },
  };
  vm.runInNewContext(`'use strict';${text}`, scope);
  return found;
}

const silent = (channels) => [Array.from({ length: channels }, () => new Float32Array(128).fill(1))];

test('each worklet is one file that needs no other', () => {
  const names = { 'worklet.bundle.js': ['idn-voice-play', 'idn-voice-mic'], 'timeline-worklet.bundle.js': ['idn-voice-timeline', 'idn-voice-recording'] };
  assert.deepEqual(Object.keys(BUNDLES), Object.keys(names));
  for (const [name, entry] of Object.entries(BUNDLES)) {
    const text = bundle(entry, read);
    assert.doesNotMatch(masked(text), /\b(?:import|export)\b/, name);
    const got = processors(text);
    assert.deepEqual(Object.keys(got), names[name]);
    for (const [k, P] of Object.entries(got)) {
      const p = new P({ processorOptions: {} });
      const out = silent(k === 'idn-voice-timeline' ? 1 : 2);
      assert.equal(p.process([], out), true, k);
      if (k !== 'idn-voice-mic') assert.ok(out[0].every((x) => x.every((v) => v === 0)), `${k}: silence with nothing to play`);
    }
  }
});

/** A bundle of these files, from a.js. */
const of = (files) => bundle('a.js', (p) => files[p]);

test('files come after what they import, once each', () => {
  const text = of({
    'a.js': "import {\n  B,\n  c,\n} from './b.js';\nimport { d } from './d.js';\n\nregister(B, c, d);\n",
    'b.js': "import { d } from './d.js';\nexport class B {}\nexport async function c() {\n  return d;\n}\n",
    'd.js': "/** The export of it: import nothing. */\nexport const d = [1, 2].map((x) => `import ${x} / export ${{ x }.x}`);\n",
  });
  const got = [];
  vm.runInNewContext(text, { register: (...xs) => got.push(...xs) });
  assert.equal(got[0].name, 'B');
  assert.equal(got[1].name, 'c');
  assert.deepEqual([...got[2]], ['import 1 / export 1', 'import 2 / export 2']);
  assert.equal(text.split('const d =').length, 2);
});

test('texts, comments and regular expressions are no code', () => {
  assert.equal(masked("a = 'it\\'s'; // export\nb"), "a = '     ';          \nb");
  assert.equal(masked('a = /[/"]/g.test(b) / 2 / c;'), 'a =       g.test(b) / 2 / c;');
  assert.equal(masked('x`a${ {b: `c`} }d`;'), 'x     {b:    }    ;');
});

test('a form it does not know stops it, with the file and line', () => {
  const b = 'export const b = 1;\n';
  for (const [src, why] of [
    ["import b from './b.js';\n", /^Error: a\.js:1: an import/],
    ["import * as b from './b.js';\n", /an import/],
    ["import { b as c } from './b.js';\n", /an import/],
    ["import './b.js';\n", /an import/],
    ["import { b } from './b.js'\nf();\n", /an import/],
    ["import { b } from 'other';\n", /only files of this package/],
    ["import { x } from './b.js';\n", /b\.js does not export x/],
    ["\nconst b = () => import('./b.js');\n", /a\.js:2: an import/],
    ['const u = import.meta.url;\n', /an import/],
    ['export default function f() {}\n', /an export/],
    ['const c = 1;\nexport { c };\n', /a\.js:2: an export/],
    ["export * from './b.js';\n", /an export/],
    ['export const { c } = f;\n', /a declaration/],
    ['const c = 1, d = 2;\n', /several names/],
    ['f()\nconst c = 1;\n', /without its semicolon/],
    ['f()\n', /no semicolon/],
    ["import { b } from './b.js';\nconst b2 = b;\nfunction sampleRate() {}\n", /sampleRate hides a global/],
    ["import { b } from './b.js';\nclass Map {}\n", /Map hides a global/],
  ]) {
    assert.throws(() => of({ 'a.js': src, 'b.js': b }), why, src);
  }
  assert.throws(() => of({ 'a.js': "import { b } from './b.js';\nconst c = b;\n", 'b.js': `${b}const c = 2;\n` }), /a\.js:2: c is a top-level name of b\.js too/);
  assert.throws(() => of({ 'a.js': "import { b } from './b.js';\nf(b);\n", 'b.js': `import { a } from './a.js';\n${b}` }), /import each other/);
});
