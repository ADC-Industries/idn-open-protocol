// Writes each AudioWorklet of this library with what it imports as one file, for a page
// whose bundler or server hands out one file at a time:
//
//   node scripts/bundle-worklets.js [OUT]     (OUT: this package's dist/)
//
// The files are put one after the other, each after what it imports, without their
// `import` and `export`. This is no general bundler: it knows only the forms these sources
// use, and stops with the file and line at any other:
//
//   import { a, b } from './file.js';     (over several lines too)
//   export const | let | function | async function | class NAME
//
// One scope holds every file, so a top-level name in two of them, or one that hides a
// global, stops it too.

import { mkdirSync, readFileSync, realpathSync, writeFileSync } from 'node:fs';
import { posix } from 'node:path';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';

/** The bundles made: their names in OUT, and the source each starts from. */
export const BUNDLES = {
  'worklet.bundle.js': 'src/worklet.js',
  'timeline-worklet.bundle.js': 'src/timeline-worklet.js',
};

/** Globals of the worklet's scope Node doesn't have. */
const WORKLET_GLOBALS = ['AudioWorkletProcessor', 'currentFrame', 'currentTime', 'registerProcessor', 'sampleRate'];

const blank = (s) => s.replace(/[^\n]/g, ' ');

/** After one of these a `/` starts a regular expression, not a division. */
const REGEX_AFTER = /(?:^|[(,=:[!&|?{};+\-*%~^<>]|\b(?:return|typeof|case|in|of|void|delete|throw|new|else|do))$/;

/**
 * `src` with its comments, texts and regular expressions blanked, every other character
 * where it was. The code inside a template's `${}` stays.
 */
export function masked(src, file = 'source') {
  let out = '';
  let i = 0;
  const fail = (what) => {
    throw new Error(`${file}:${src.slice(0, i).split('\n').length}: ${what}`);
  };
  /** For each template open around here: the braces open inside its `${}`. */
  const templates = [];
  const take = (n, keep) => {
    const s = src.slice(i, i + n);
    out += keep ? s : blank(s);
    i += n;
  };
  /** A template's text up to its end or its next `${`. */
  const templateText = () => {
    let j = i;
    while (j < src.length && src[j] !== '`' && !(src[j] === '$' && src[j + 1] === '{')) j += src[j] === '\\' ? 2 : 1;
    if (j >= src.length) fail('a template without an end');
    const ends = src[j] === '`';
    take(j - i + (ends ? 1 : 2), false);
    if (!ends) templates.push(0);
  };
  while (i < src.length) {
    const c = src[i];
    const rest = src.slice(i, i + 2);
    if (rest === '//') {
      const end = src.indexOf('\n', i);
      take((end < 0 ? src.length : end) - i, false);
    } else if (rest === '/*') {
      const end = src.indexOf('*/', i + 2);
      if (end < 0) fail('a comment without an end');
      take(end + 2 - i, false);
    } else if (c === "'" || c === '"') {
      let j = i + 1;
      while (j < src.length && src[j] !== c && src[j] !== '\n') j += src[j] === '\\' ? 2 : 1;
      if (src[j] !== c) fail('a text without an end');
      // (Left as an empty text: a file it names is read from the source itself.)
      out += c + blank(src.slice(i + 1, j)) + c;
      i = j + 1;
    } else if (c === '`') {
      take(1, false);
      templateText();
    } else if (c === '/' && REGEX_AFTER.test(out.trimEnd())) {
      let j = i + 1;
      let set = false;
      while (j < src.length && src[j] !== '\n' && (set || src[j] !== '/')) {
        if (src[j] === '\\') j++;
        else if (src[j] === '[') set = true;
        else if (src[j] === ']') set = false;
        j++;
      }
      if (src[j] !== '/') fail('a regular expression without an end');
      take(j + 1 - i, false);
    } else if (templates.length && c === '}' && templates.at(-1) === 0) {
      templates.pop();
      take(1, false);
      templateText();
    } else {
      if (templates.length && c === '{') templates[templates.length - 1]++;
      if (templates.length && c === '}') templates[templates.length - 1]--;
      take(1, true);
    }
  }
  if (templates.length) fail('a template without an end');
  return out;
}

const IMPORT = /^import\s*\{([^{}]*)\}\s*from\s*(['"])( *)\2\s*;/;
const NAME = /^[A-Za-z_$][\w$]*$/;
const DECLARATION = /^(?:const|let|var|class|async\s+function|function)\s*(\*?)\s*([A-Za-z_$][\w$]*)?/;

/**
 * One source taken apart: its text without `import` and `export`, the files it imports
 * with the names it takes, the names it exports and those it declares at its top level.
 */
function parse(src, file) {
  const m = masked(src, file);
  const line = (at) => src.slice(0, at).split('\n').length;
  const fail = (at, what) => {
    throw new Error(`${file}:${line(at)}: ${what}`);
  };
  const imports = [];
  const exported = new Set();
  const declared = new Map();
  /** Spans taken out: [from, to]. */
  const cut = [];
  let depth = 0;
  let i = 0;
  /** A declaration at `at`: its name, once it is one this knows. */
  const declare = (at) => {
    const d = DECLARATION.exec(m.slice(at));
    if (!d || !d[2]) fail(at, 'a declaration this script does not know');
    if (/^(?:const|let|var)/.test(d[0])) {
      // Several names in one statement: a comma outside every bracket.
      let open = 0;
      for (let j = at + d[0].length; j < m.length && !(open === 0 && m[j] === ';'); j++) {
        if ('([{'.includes(m[j])) open++;
        else if (')]}'.includes(m[j])) open--;
        else if (m[j] === ',' && open === 0) fail(at, 'several names declared in one statement');
      }
    }
    if (declared.has(d[2])) fail(at, `${d[2]} is declared twice`);
    declared.set(d[2], line(at));
    return d;
  };
  while (i < m.length) {
    const c = m[i];
    if ('([{'.includes(c)) depth++;
    else if (')]}'.includes(c)) depth--;
    if (!/[A-Za-z_$]/.test(c)) {
      // (A number's letters are no name.)
      i += /\d/.test(c) ? /^[\w$.]+/.exec(m.slice(i))[0].length : 1;
      continue;
    }
    const word = /^[\w$]+/.exec(m.slice(i))[0];
    const before = m.slice(0, i).trimEnd();
    const property = before.endsWith('.') && !before.endsWith('..');
    const starts = depth === 0 && /(?:^|[;}])$/.test(before);
    let next = i + word.length;
    if (property) {
      i = next;
      continue;
    }
    if (word === 'import') {
      const f = starts && IMPORT.exec(m.slice(i));
      if (!f) fail(i, "an import this script does not know (only: import { a, b } from './file.js';)");
      next = i + f[0].length;
      const names = f[1].split(',').map((n) => n.trim()).filter(Boolean);
      for (const n of names) if (!NAME.test(n)) fail(i, `an import this script does not know: { ${n} }`);
      const from = /(['"])([^'"]*)\1\s*;$/.exec(src.slice(i, next))[2];
      if (!/^\.\.?\/.*\.js$/.test(from)) fail(i, `only files of this package can be imported, not ${from}`);
      imports.push({ from: posix.join(posix.dirname(file), from), names, line: line(i) });
      cut.push([i, src[next] === '\n' ? next + 1 : next]);
    } else if (word === 'export') {
      const at = i + word.length + /^\s*/.exec(m.slice(next))[0].length;
      if (!starts || !/^(?:const|let|class|function|async\s+function)\b/.test(m.slice(at))) {
        fail(i, 'an export this script does not know (only: export const, let, function, async function or class NAME)');
      }
      const d = declare(at);
      exported.add(d[2]);
      cut.push([i, at]);
      next = at + d[0].length;
    } else if (starts && /^(?:const|let|var|class|function|async)$/.test(word)) {
      if (word !== 'async' || /^async\s+function\b/.test(m.slice(i))) next = i + declare(i)[0].length;
    } else if (depth === 0 && !starts && /^(?:const|let|var)$/.test(word)) {
      fail(i, 'a declaration after a statement without its semicolon');
    }
    i = next;
  }
  // (What follows must not be read as going on with it.)
  if (!/[;}]$/.test(m.trimEnd())) fail(m.trimEnd().length, 'the last statement has no semicolon');
  let text = '';
  let at = 0;
  for (const [from, to] of cut) {
    text += src.slice(at, from);
    at = to;
  }
  text += src.slice(at);
  return { imports, exported, declared, text: `${text.trim()}\n` };
}

/**
 * The bundle of `entry`: the text of one file with it and all it imports.
 * @param {string} entry its path in the package, with `/`
 * @param {(path: string) => string} read a file's text by that path
 */
export function bundle(entry, read) {
  const files = new Map();
  const order = [];
  const visit = (path, chain) => {
    if (chain.includes(path)) throw new Error(`${[...chain, path].join(' -> ')}: these import each other`);
    if (files.has(path)) return;
    const f = parse(read(path), path);
    files.set(path, f);
    for (const im of f.imports) {
      visit(im.from, [...chain, path]);
      for (const n of im.names) {
        if (!files.get(im.from).exported.has(n)) throw new Error(`${path}:${im.line}: ${im.from} does not export ${n}`);
      }
    }
    order.push(path);
  };
  visit(entry, []);

  const owner = new Map();
  for (const path of order) {
    for (const [name, line] of files.get(path).declared) {
      if (owner.has(name)) throw new Error(`${path}:${line}: ${name} is a top-level name of ${owner.get(name)} too: rename one`);
      if (name in globalThis || WORKLET_GLOBALS.includes(name)) throw new Error(`${path}:${line}: ${name} hides a global: rename it`);
      owner.set(name, path);
    }
  }
  const text = [
    `// ${entry} and what it imports, in one file. Made by scripts/bundle-worklets.js from:`,
    `// ${order.join(', ')}.`,
    '// MIT OR Apache-2.0, ADC Industries. Change the sources, not this file.',
    '',
    ...order.map((path) => `// ---------- ${path}\n\n${files.get(path).text}`),
  ].join('\n');
  // (Parsed, not run: strict, as a module is.)
  new vm.Script(`'use strict';${text}`, { filename: entry });
  return text;
}

if (process.argv[1] && realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const root = fileURLToPath(new URL('../', import.meta.url));
  const out = process.argv[2] ?? `${root}dist`;
  try {
    const made = Object.entries(BUNDLES).map(([name, entry]) => [name, bundle(entry, (p) => readFileSync(root + p, 'utf8'))]);
    mkdirSync(out, { recursive: true });
    for (const [name, text] of made) writeFileSync(`${out}/${name}`, text);
  } catch (e) {
    console.error(`bundle-worklets: ${e.message}`);
    process.exit(1);
  }
}
