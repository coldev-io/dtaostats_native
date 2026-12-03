// Check that the Part 1 frontend reads our files: its own normalise() and page renderer.
//
//   node tests/frontend-check.mjs <frontend checkout> <folder with dtaostats.json and .csv>
//
// Passes when every subnet row has a price and a moving price, one row is the dereg
// candidate, and the rendered page shows no NaN or undefined.
import { readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import assert from 'node:assert/strict';

const [frontend, dir] = process.argv.slice(2).map((p) => resolve(p));
if (!frontend || !dir) {
  console.error('usage: node tests/frontend-check.mjs <frontend checkout> <data folder>');
  process.exit(2);
}
const load = (f) => import(pathToFileURL(join(frontend, 'public', f)).href);
const { normalise } = await load('data.js');
const { renderPage } = await load('page.js');
const { renderFooter } = await load('format.js');
const { DEFAULT_SORT } = await load('columns.js');

const json = JSON.parse(readFileSync(join(dir, 'dtaostats.json'), 'utf8'));
const csv = readFileSync(join(dir, 'dtaostats.csv'), 'utf8');
const data = normalise(json, csv);

assert.equal(data.block, json.block);
assert.ok(data.rows.length > 100, `only ${data.rows.length} rows`);
assert.ok(data.rows.every((r) => Number.isFinite(r.price) && Number.isFinite(r.moving_price)), 'price and moving price on every row');
assert.equal(data.rows.filter((r) => r.dereg === 'now').length, 1, 'one dereg candidate');
const page = renderPage(data, DEFAULT_SORT, data.time);
const text = page.replace(/<[^>]*>/g, '');
assert.doesNotMatch(text, /NaN|undefined/);
const footer = renderFooter(data.block, data.rows, data.totals);
const ready = Object.values(json.horizons ?? {}).filter((h) => h.from_block !== null).map((h) => `${h.days}d${h.miners_sell ? '+miners' : ''}@${h.from_block}`);
console.log(`frontend OK: block ${data.block}, ${data.rows.length} rows, dereg sn${data.rows.find((r) => r.dereg === 'now').sn}, horizons ready: ${ready.join(' ') || 'none yet'}`);
console.log(`footer: ${footer.replace(/<[^>]*>/g, '').trim()}`);
