import { compactHex } from '@acala-network/chopsticks-core';
import { prefix } from './state.mjs';

/** Batch the public neuron keys and their common stake/ownership reads.
 * This changes only the read cache, never fork storage or chain state.
 */
export async function warmNeurons(head,provider){
  const keys=[],storagePrefix='0x'+prefix('SubtensorModule','Keys').toString('hex');let startKey;
  for(let page=0;page<128;page++){
    const part=await head.getKeysPaged({prefix:storagePrefix,startKey,pageSize:1000});
    keys.push(...part);if(part.length<1000)break;
    if(part.at(-1)===startKey)throw new Error('Neuron pagination did not advance');startKey=part.at(-1);
    if(page===127)throw new Error('Neuron key prefetch exceeds limit');
  }
  const records=[];
  for(let offset=0;offset<keys.length;offset+=512){
    const part=keys.slice(offset,offset+512),values=await head.getMany(part);
    part.forEach((key,i)=>{const hotkey=values[i];if(hotkey&&/^0x[0-9a-f]{64}$/i.test(hotkey))records.push({hotkey,netuid:Buffer.from(key.slice(2),'hex').readUInt16LE(32)});});
  }
  const query=(await head.meta).query.subtensorModule,wanted=new Set();
  for(const {hotkey,netuid} of records){
    wanted.add(compactHex(query.owner(hotkey)));
    wanted.add(compactHex(query.totalHotkeyAlpha(hotkey,netuid)));
    wanted.add(compactHex(query.totalHotkeyAlpha(hotkey,0)));
  }
  const missing=[...wanted].filter(key=>!provider.cache.has(JSON.stringify(['state_getStorage',[key,head.hash]])));
  for(let offset=0;offset<missing.length;offset+=512)await head.getMany(missing.slice(offset,offset+512));
  await provider.save();
  console.error(JSON.stringify({event:'neurons_warmed',records:records.length,additional_keys:missing.length,rpc:provider.stats}));
}
