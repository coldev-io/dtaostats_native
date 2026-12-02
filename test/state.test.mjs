import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { schema, keyFor, decode, metrics, price } from '../src/state.mjs';
import { CachedProvider } from '../src/provider.mjs';
import { attachReturns, compactAt, decodeStake, validatePositions } from '../src/positions.mjs';

const snapshot=JSON.parse(await readFile(new URL('../examples/snapshot-9631241.json',import.meta.url),'utf8'));

test('Substrate key and live SN72 price agree with the Python fixture',()=>{
  assert.equal(keyFor(schema.subnets.tao,72),'0x658faa385070e074c85bf6b568cf05557a57dce016211512d1700561066b85a34800');
  const s=snapshot.subnets.find(s=>s.netuid===72),row=metrics(s,snapshot.globals);
  assert.ok(Math.abs(price(s)-.0015674302749642912)<1e-14);
  assert.equal(row.burnpct,s.weights[4]);assert.equal(row.alpha_held,s.total_staked+s.protocol_alpha);
  assert.equal(row.tao_dereg_excess,null);
});
test('decoders refuse malformed values and preserve missing defaults',()=>{
  assert.throws(()=>decode('0x02',{codec:'bool',storage:'test'}));
  assert.throws(()=>decode('0x00',{codec:'token',storage:'test'}));
  assert.throws(()=>decode('0x14',{codec:'weights',storage:'test'}));
  assert.throws(()=>decode(null,{codec:'u64',storage:'required'}));
  assert.equal(decode(null,{codec:'u64',default:null}),null);
});
test('provider refuses live mutations',async()=>{
  const provider=new CachedProvider('http://127.0.0.1:1');
  await assert.rejects(provider.send('author_submitExtrinsic',['0x00']),/refuses/);
  await assert.rejects(provider.send('state_getStorage',['0x00']),/Unpinned/);
});
test('concurrent storage reads are coalesced and negative lookups cached',async()=>{
  const p=new CachedProvider('http://127.0.0.1:1');let calls=0;
  p.request=async(method,params)=>{calls++;assert.equal(method,'state_queryStorageAt');return [{block:params[1],changes:params[0].map((k,i)=>[k,i===0?'0x01':null])}];};
  const hash='0x'+'11'.repeat(32);
  assert.deepEqual(await Promise.all([p.send('state_getStorage',['0xaa',hash]),p.send('state_getStorage',['0xbb',hash])]),['0x01',null]);
  assert.equal(await p.send('state_getStorage',['0xbb',hash]),null);assert.equal(calls,1);
});
test('completed prefetch recognizes absent storage without another RPC',async()=>{
  const p=new CachedProvider('http://127.0.0.1:1'),prefix='0x'+'22'.repeat(32),hash='0x'+'11'.repeat(32);
  p.prefetchRules.set(prefix,32);p.request=async(method)=>{assert.equal(method,'state_getKeysPaged');return [];};
  assert.equal(await p.send('state_getStorage',[prefix+'4800',hash]),null);
  p.request=()=>{throw new Error('Unexpected request');};
  assert.equal(await p.send('state_getStorage',[prefix+'4900',hash]),null);
});
test('position accounting computes returns from actual stake, never from total-stake growth',()=>{
  assert.deepEqual(compactAt(Buffer.from([0x21,0x03]),0),[200n,2]);
  assert.equal(decodeStake('0x00',72),null);
  assert.throws(()=>decodeStake('0x01',72));assert.throws(()=>validatePositions([{netuid:0}]));
  const result={_meta:{simulation_blocks:201600},sn72:{trading_price:2,forecast:{price:1}}};
  attachReturns(result,[{netuid:72,stake_rao:'1000000000'}],[{netuid:72,stake_rao:'1100000000'}]);
  assert.ok(Math.abs(result.sn72.forecast.staking_yield_pct-10)<1e-10);
  assert.ok(Math.abs(result.sn72.yield_4wpct+45)<1e-10);
});
