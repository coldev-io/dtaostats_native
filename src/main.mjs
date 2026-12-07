import { Api, Blockchain, BuildBlockMode, inherentProviders } from '@acala-network/chopsticks-core';
import { createHash } from 'node:crypto';
import { mkdir, readFile, rename, writeFile } from 'node:fs/promises';
import { resolve, dirname } from 'node:path';
import { pathToFileURL } from 'node:url';
import { parseArgs } from 'node:util';
import { CachedProvider } from './provider.mjs';
import { capture, report, prefix } from './state.mjs';
import { attachReturns, readPositions, validatePositions } from './positions.mjs';
import { warmNeurons } from './warm.mjs';

async function atomic(path,value){await mkdir(dirname(path),{recursive:true});await writeFile(path+'.tmp',JSON.stringify(value,null,2)+'\n');await rename(path+'.tmp',path);}

export async function main(args=process.argv.slice(2)) {
  const {values}=parseArgs({args,options:{endpoint:{type:'string',default:process.env.SUBTENSOR_ENDPOINT||'https://archive.chain.opentensor.ai:443'},
    block:{type:'string'},blocks:{type:'string',default:'360'},output:{type:'string',default:'output'},cache:{type:'string',default:'cache/rpc.json'},
    positions:{type:'string'},'warm-neurons':{type:'boolean',default:false},'progress-every':{type:'string',default:'60'},help:{type:'boolean',default:false}}});
  if(values.help){console.log('node src/main.mjs [--endpoint HTTPS_ARCHIVE] [--block HEIGHT_OR_HASH] [--blocks 360] [--output output] [--cache cache/rpc.json]');return;}
  const blocks=Number(values.blocks),progress=Number(values['progress-every']);
  if(!Number.isSafeInteger(blocks)||blocks<0||blocks>201600||!Number.isSafeInteger(progress)||progress<1)throw new Error('blocks must be 0..201600 and progress-every must be a positive integer');
  const positions=values.positions?validatePositions(JSON.parse(await readFile(values.positions,'utf8'))):[];
  const provider=new CachedProvider(values.endpoint,values.cache);await provider.load();
  const at=values.block;
  let hash;
  if(at==null)hash=await provider.send('chain_getFinalizedHead',[]);
  else if(/^0x[0-9a-f]{64}$/i.test(at))hash=at;
  else if(/^\d+$/.test(at))hash=await provider.send('chain_getBlockHash',[Number(at)]);
  else throw new Error('Invalid block height/hash');
  if(!hash)throw new Error('Block not found');
  const header=await provider.send('chain_getHeader',[hash]),api=new Api(provider);await api.isReady;
  const chain=new Blockchain({api,buildBlockMode:BuildBlockMode.Manual,inherentProviders,header:{hash,number:Number(header.number)},
    mockSignatureHost:false,allowUnresolvedImports:true,registeredTypes:{},offchainWorker:false,maxMemoryBlockCount:8,
    processQueuedMessages:false,saveBlocks:false});
  const started=performance.now(),output=resolve(values.output);let interrupted=false;
  const stop=()=>{interrupted=true;void provider.save().finally(()=>process.exit(130));};process.once('SIGINT',stop);process.once('SIGTERM',stop);
  const heartbeat=setInterval(()=>console.error(JSON.stringify({event:'heartbeat',seconds:(performance.now()-started)/1000,rpc:provider.stats,active_method:provider.activeMethod,cache_entries:provider.cache.size})),30000);
  try{
    const meta=await chain.head.meta;
    for(const [section,pallet] of [['subtensorModule','SubtensorModule'],['commitments','Commitments'],['alphaAssets','AlphaAssets'],['limitOrders','LimitOrders']]){
      for(const field of Object.values(meta.query[section]||{})){
        if(!field.meta.type.isMap)continue;
        const hashers=field.meta.type.asMap.hashers;
        const first=hashers[0].toString();
        const length=first==='Identity'?(hashers.length===1?32:34):
          first==='Twox64Concat'&&hashers.length===1?32:
          first==='Blake2_128Concat'&&hashers.length>1?80:null;
        if(length)provider.prefetchRules.set('0x'+prefix(pallet,field.meta.name.toString()).toString('hex'),length);
      }
    }
    const wasm=Buffer.from((await chain.head.wasm).slice(2),'hex'),wasmHash=createHash('sha256').update(wasm).digest('hex');
    const source={genesis_hash:await provider.send('chain_getBlockHash',[0]),finalized_head_requested:at==null};
    const initial=await capture(chain.head,source);await atomic(resolve(output,'snapshot.json'),initial);
    if(values['warm-neurons'])await warmNeurons(chain.head,provider);
    const initialPositions=await readPositions(chain.head,positions);
    for(let i=0;i<blocks;i++){
      if(interrupted)throw new Error('Interrupted; forecast was not published');
      const before=chain.head.number;await chain.newBlock({transactions:[]});
      // Chopsticks logs some build failures instead of rejecting its promise.
      if(chain.head.number!==before+1)throw new Error(`Runtime did not advance at block ${before+1}; see preceding runtime error`);
      if((i+1)%progress===0||i+1===blocks)console.error(JSON.stringify({event:'progress',completed:i+1,total:blocks,seconds:(performance.now()-started)/1000,rpc:provider.stats}));
    }
    const final=blocks?await capture(chain.head,source):initial;
    await atomic(resolve(output,'final-state.json'),final);
    const seconds=(performance.now()-started)/1000;
    const result=report(initial,final,blocks,{runtime_wasm_sha256:wasmHash,final_block:final.source.block,
      final_block_hash:final.source.block_hash,total_seconds:seconds,rpc:provider.stats,
      blocks_per_second:blocks?blocks/seconds:null});
    if(positions.length)attachReturns(result,initialPositions,await readPositions(chain.head,positions));
    await atomic(resolve(output,'dtaostats.json'),result);
    console.error(JSON.stringify({event:'published',output,blocks,seconds,rpc:provider.stats}));
  }finally{clearInterval(heartbeat);process.removeListener('SIGINT',stop);process.removeListener('SIGTERM',stop);await provider.save();await chain.close();}
}

if(process.argv[1]&&import.meta.url===pathToFileURL(resolve(process.argv[1])).href){
  main().then(()=>process.exit(0),error=>{console.error(error.stack||error.message);process.exit(1);});
}
