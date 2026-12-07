import { readFile } from 'node:fs/promises';
import { blake2AsU8a, xxhashAsU8a } from '@polkadot/util-crypto';

const schemas=new Map(await Promise.all([497,498].map(async version=>[version,
  JSON.parse(await readFile(new URL(`runtime-${version}.json`,import.meta.url),'utf8'))])));
export function schemaFor(version) {
  if(!schemas.has(version))throw new Error(`Unsupported runtime version ${version}; review and validate the schema first`);
  return schemas.get(version);
}
export const schema=schemaFor(498);
export const prefix=(pallet,storage)=>Buffer.concat([Buffer.from(xxhashAsU8a(pallet,128)),Buffer.from(xxhashAsU8a(storage,128))]);
export function keyFor(field,netuid) {
  let key=prefix(field.pallet,field.storage);
  if(field.map) {
    const arg=Buffer.alloc(2);arg.writeUInt16LE(field.arg??netuid);
    if(field.map==='Twox64Concat')key=Buffer.concat([key,Buffer.from(xxhashAsU8a(arg,64))]);
    else if(field.map==='Blake2_128Concat')key=Buffer.concat([key,Buffer.from(blake2AsU8a(arg,128))]);
    else if(field.map!=='Identity')throw new Error('Unsupported map hasher');
    key=Buffer.concat([key,arg]);
  }
  return '0x'+key.toString('hex');
}
function uint(data){let n=0n;for(let i=data.length-1;i>=0;i--)n=(n<<8n)+BigInt(data[i]);return n;}
export function decode(raw,field) {
  if(raw==null) {if(!Object.hasOwn(field,'default'))throw new Error(`Required storage absent: ${field.storage}`);return field.default;}
  const b=Buffer.from(raw.slice(2),'hex'),kind=field.codec;
  if(kind==='oracle') {
    if(b.length!==24)throw new Error('Malformed oracle state');
    return {accepted:Number(uint(b.subarray(0,8))),feed:Number(uint(b.subarray(8,16))),fed_at:Number(uint(b.subarray(16,24)))};
  }
  if(kind==='weights'||kind==='gamma') {
    if(!b.length)throw new Error('Truncated SCALE vector');
    const mode=b[0]&3;if(mode===3)throw new Error('Oversized SCALE vector');
    const pos=[1,2,4][mode],count=Number(uint(b.subarray(0,pos))>>2n),size=kind==='weights'?8:10;
    if(count>256||b.length!==pos+count*size)throw new Error('Malformed SCALE vector');
    return Array.from({length:count},(_,i)=>kind==='weights'?Number(uint(b.subarray(pos+i*size,pos+(i+1)*size)))/Number(2n**64n-1n):
      [b.readUInt16LE(pos+i*size),Number(uint(b.subarray(pos+i*size+2,pos+(i+1)*size)))/Number(2n**64n-1n)]);
  }
  const size={u16:2,u64:8,token:8,bool:1,i96f32:16,u96f32:16,u64f64:16,perquintill:8,weight:8}[kind];
  if(b.length!==size)throw new Error(`Malformed ${field.storage}: expected ${size} bytes, got ${b.length}`);
  let n=uint(b);if(kind==='i96f32'&&(b[15]&128))n-=2n**128n;
  if(kind==='bool'){if(n>1n)throw new Error('Invalid boolean');return n===1n;}
  const divisor={token:1e9,i96f32:2**32,u96f32:2**32,u64f64:2**64,perquintill:1e18,weight:Number(2n**64n-1n)}[kind]??1;
  return Number(n)/divisor;
}

export async function capture(head,source) {
  const version=await head.runtimeVersion;
  if(version.specName!=='node-subtensor')throw new Error(`Unsupported runtime ${version.specName}/${version.specVersion}`);
  const schema=schemaFor(version.specVersion);
  const networkPrefix='0x'+prefix('SubtensorModule','NetworksAdded').toString('hex');
  let startKey,networkKeys=[];
  for(let page=0;page<1024;page++) {
    const keys=await head.getKeysPaged({prefix:networkPrefix,startKey,pageSize:256});
    networkKeys.push(...keys);if(keys.length<256)break;
    if(keys.at(-1)===startKey)throw new Error('Pagination did not advance');startKey=keys.at(-1);
    if(page===1023)throw new Error('Pagination limit exceeded');
  }
  const flags=await head.getMany(networkKeys);
  const netuids=networkKeys.filter((_,i)=>flags[i]==='0x01').map(k=>Buffer.from(k.slice(-4),'hex').readUInt16LE()).filter(n=>n>0).sort((a,b)=>a-b);
  const subnets=netuids.map(netuid=>({netuid})),globals={};
  const descriptors=[...Object.entries(schema.globals).map(([name,f])=>({name,f,target:globals})),
    ...subnets.flatMap(s=>Object.entries(schema.subnets).map(([name,f])=>({name,f,target:s,netuid:s.netuid})))];
  const requested=descriptors.filter(d=>!d.f.constant),keys=requested.map(d=>keyFor(d.f,d.netuid));
  const raw=await head.getMany(keys);
  requested.forEach((d,i)=>{d.target[d.name]=decode(raw[i],d.f);});
  descriptors.filter(d=>d.f.constant).forEach(d=>{d.target[d.name]=d.f.default;});
  for(const s of subnets)s.issuance=s.alpha_in+s.alpha_out+s.alpha_reservoir;
  const timestamp=globals.timestamp/1000;delete globals.timestamp;
  return {schema_version:1,source:{...source,block:head.number,block_hash:head.hash,spec_version:version.specVersion,timestamp,runtime_source:schema.runtime_source},
    globals,subnets,raw_storage:Object.fromEntries(keys.map((k,i)=>[k,raw[i]??null]))};
}

export function price(s){return s.mechanism===0?1:s.alpha_in>0?(1-s.quote_weight)/s.quote_weight*s.tao/s.alpha_in:0;}
export function metrics(s,g){
  const held=s.total_staked+s.protocol_alpha,w=s.quote_weight;
  const locked=s.alpha_in>0?s.tao*Math.exp(-(1-w)/w*Math.log1p(held/s.alpha_in)):s.tao;
  const low=s.alpha_in+held>0?(1-w)/w*locked/(s.alpha_in+held):0;
  const root=g.root_tao*g.tao_weight;
  return {price:price(s),trading_price:price(s),low_price:low,tao_in:s.tao,alpha_in:s.alpha_in,
    alpha_out:s.alpha_out,alpha_held:held,alpha_burned:s.alpha_burned,alpha_ratio:held?s.alpha_in/held:null,
    tao_locked:locked,tao_dereg_excess:null,liq_price:held?s.tao/held:null,root_prop:root+s.issuance>0?root/(root+s.issuance):0,
    yield_4wpct:null,burnpct:s.weights[4]*s.miner_burned,moving_price:s.moving_price,quote_weight:w,
    protocol_alpha:s.protocol_alpha,miner_burn_fraction:s.miner_burned,emission_weights:s.weights,gamma_shares:s.gamma_shares,
    total_staked:s.total_staked,alpha_issuance:s.issuance,tao_reservoir:s.tao_reservoir,alpha_reservoir:s.alpha_reservoir};
}

export function report(initial,final,blocks,details={}) {
  const ends=new Map(final.subnets.map(s=>[s.netuid,s]));
  const result={time:initial.source.timestamp,block:initial.source.block,_meta:{schema_version:1,source:initial.source,
    engine:'wasm-runtime',simulation_blocks:blocks,scenario:'no-user-transactions',accuracy:'State transitions execute the pinned on-chain Wasm; liquidation metrics are analytical weighted-pool estimates.',
    assumptions:['No discretionary transactions or new oracle/drand feeds','Timestamp inherents generated by Chopsticks','Existing scheduled calls and runtime hooks execute normally','Unresolved host imports trap if invoked; signatures are not mocked',
      'No individual-stake return is inferred from total subnet stake'],
    unavailable:{tao_dereg_excess:'Legacy/custom dissolution semantics are not inferred',yield_4wpct:'Individual validator stake return requires position-level accounting'},...details}};
  for(const s of initial.subnets){const row=metrics(s,initial.globals),end=ends.get(s.netuid);row.forecast={blocks,price:end?price(end):null,staking_yield_pct:null,total_return_pct:null,
    alpha_in:end?.alpha_in??null,tao_in:end?.tao??null,alpha_issuance:end?.issuance??null};result['sn'+s.netuid]=row;}
  return result;
}
