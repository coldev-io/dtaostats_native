import { HttpProvider } from '@polkadot/rpc-provider';
import { mkdir, readFile, rename, writeFile } from 'node:fs/promises';
import { dirname } from 'node:path';

const ALLOWED = new Set(['state_getStorage','state_getKeysPaged','state_queryStorageAt','state_getMetadata',
  'state_getRuntimeVersion','chain_getFinalizedHead','chain_getHeader','chain_getBlockHash','chain_getBlock',
  'system_chain','system_properties','system_name','system_version','rpc_methods']);
const sleep = ms => new Promise(resolve => setTimeout(resolve,ms));

/** Read-only provider. Coalesce on-demand storage reads into state_queryStorageAt. */
export class CachedProvider extends HttpProvider {
  cache = new Map(); pending = []; timer; queue = Promise.resolve();
  stats = {http_requests:0,response_bytes:0,cache_hits:0,storage_keys:0};
  prefetchRules = new Map(); prefetched = new Map(); completePrefixes = new Set(); activeMethod;
  constructor(endpoint, cacheFile) {
    super(endpoint); this.endpoint=endpoint; this.cacheFile=cacheFile;
    if (!/^https?:\/\//.test(endpoint)) throw new Error('Use an HTTP(S) archive endpoint');
  }
  async load() {
    if (!this.cacheFile) return;
    try { const saved=JSON.parse(await readFile(this.cacheFile,'utf8')); if(saved.endpoint===this.endpoint) {
      this.cache=new Map(saved.entries);
      this.completePrefixes=new Set(saved.completePrefixes||[]);
      for(const [key,value] of saved.entries){const [method,params]=JSON.parse(key);if(method==='state_queryStorageAt')this.seedStorage(params,value);}
    } }
    catch(error) { if(error.code!=='ENOENT') throw error; }
  }
  async save() {
    if (!this.cacheFile) return;
    await mkdir(dirname(this.cacheFile),{recursive:true});
    const temporary=this.cacheFile+'.tmp';
    await writeFile(temporary,JSON.stringify({endpoint:this.endpoint,entries:[...this.cache],completePrefixes:[...this.completePrefixes]}));
    await rename(temporary,this.cacheFile);
  }
  async request(method,params) {
    const run=async()=>{
      this.activeMethod=method;
      for(let attempt=0;attempt<8;attempt++) {
        this.stats.http_requests++;
        const response=await fetch(this.endpoint,{method:'POST',headers:{'content-type':'application/json'},
          body:JSON.stringify({jsonrpc:'2.0',id:1,method,params}),signal:AbortSignal.timeout(60000)});
        if([429,502,503,504].includes(response.status)&&attempt<7) {
          const retryAfter=Number(response.headers.get('retry-after'));
          await response.arrayBuffer();
          await sleep(Math.min(60000,Math.max(2000*2**attempt,Number.isFinite(retryAfter)?retryAfter*1000:0)));
          continue;
        }
        if(!response.ok) throw new Error(`Archive RPC HTTP ${response.status}`);
        const text=await response.text();this.stats.response_bytes+=Buffer.byteLength(text);
        const body=JSON.parse(text); if(body.error) throw new Error(`${method}: ${JSON.stringify(body.error)}`);
        if(!Object.hasOwn(body,'result')) throw new Error('RPC result absent');
        // A small fixed pause bounds sustained public-node load, including pagination.
        await sleep(200);
        this.activeMethod=undefined;
        return body.result;
      }
    };
    const result=this.queue.then(run);this.queue=result.catch(()=>{});return result;
  }
  async send(method,params) {
    if(!ALLOWED.has(method)) throw new Error(`Read-only provider refuses ${method}`);
    const cacheable=method!=='chain_getFinalizedHead' && !(method==='chain_getHeader'&&!params[0]) &&
      !(method==='chain_getBlockHash'&&params[0]==null) &&
      !(method.startsWith('state_') && !params.some(p=>typeof p==='string'&&/^0x[0-9a-f]{64}$/i.test(p)));
    const key=JSON.stringify([method,params]);
    if(cacheable&&this.cache.has(key)) {this.stats.cache_hits++;return this.cache.get(key);}
    if(method==='state_getStorage') {
      if(!params[1]) throw new Error('Unpinned storage read refused');
      const rule=this.prefetchRules.get(params[0].slice(0,66));
      if(rule){
        const prefix=params[0].slice(0,2+rule*2),group=prefix+':'+params[1];
        if(!this.completePrefixes.has(group)){
          if(!this.prefetched.has(group))this.prefetched.set(group,this.prefetch(prefix,params[1]));
          await this.prefetched.get(group);
        }
        if(this.cache.has(key)){this.stats.cache_hits++;return this.cache.get(key);}
        if(this.completePrefixes.has(group)){this.cache.set(key,null);this.stats.cache_hits++;return null;}
      }
      return new Promise((resolve,reject)=>{
        this.pending.push({params,key,resolve,reject});
        if(!this.timer) this.timer=setTimeout(()=>{this.timer=undefined;void this.flush();},8);
      });
    }
    const value=await this.request(method,params);
    if(method==='state_queryStorageAt')this.seedStorage(params,value);
    if(cacheable&&value!=null) this.cache.set(key,value);
    return value;
  }
  seedStorage(params,response) {
    for(const page of response||[]){
      if(page.block!==params[1])continue;
      for(const [key,value] of page.changes)this.cache.set(JSON.stringify(['state_getStorage',[key,page.block]]),value);
    }
  }
  async prefetch(prefix,hash){
    let start=null;
    for(let page=0;page<4;page++){
      const keys=await this.send('state_getKeysPaged',[prefix,256,start,hash]);
      if(keys.length){await this.send('state_queryStorageAt',[keys,hash]);}
      if(keys.length<256){this.completePrefixes.add(prefix+':'+hash);return;}
      start=keys.at(-1);
    }
  }
  async flush() {
    const pending=this.pending.splice(0),groups=new Map();
    for(const entry of pending) {const hash=entry.params[1];if(!groups.has(hash))groups.set(hash,[]);groups.get(hash).push(entry);}
    for(const [hash,entries] of groups) {
      for(let offset=0;offset<entries.length;offset+=256) {
        const part=entries.slice(offset,offset+256),keys=[...new Set(part.map(e=>e.params[0]))];
        try {
          const response=await this.request('state_queryStorageAt',[keys,hash]);
          if(response.length!==1||response[0].block!==hash) throw new Error('Archive returned unpinned storage');
          const values=new Map(response[0].changes);
          this.stats.storage_keys+=keys.length;
          for(const entry of part) {
            if(!values.has(entry.params[0])) throw new Error('Archive returned incomplete storage');
            const value=values.get(entry.params[0]);this.cache.set(entry.key,value);entry.resolve(value);
          }
        } catch(error) {for(const entry of part)entry.reject(error);}
      }
    }
  }
}
