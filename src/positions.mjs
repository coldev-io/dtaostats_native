import { decodeAddress } from '@polkadot/util-crypto';

export function compactAt(buffer,offset){
  if(offset>=buffer.length)throw new Error('Truncated compact value');
  const mode=buffer[offset]&3,size=mode===3?(buffer[offset]>>2)+4:[1,2,4][mode],start=offset+(mode===3?1:0);
  if(start+size>buffer.length)throw new Error('Truncated compact value');
  let value=0n;for(let i=start+size-1;i>=start;i--)value=(value<<8n)+BigInt(buffer[i]);
  return [mode===3?value:value>>2n,start+size];
}

export function decodeStake(raw,netuid){
  const b=Buffer.from(raw.slice(2),'hex');
  if(b.length===1&&b[0]===0)return null;
  if(b[0]!==1||b.length<66)throw new Error('Malformed Option<StakeInfo>');
  const [uid,pos]=compactAt(b,65);if(Number(uid)!==netuid)throw new Error('Stake API returned the wrong subnet');
  return compactAt(b,pos)[0];
}

export function validatePositions(positions){
  if(!Array.isArray(positions)||positions.length>256)throw new Error('Positions must be an array of at most 256 records');
  const seen=new Set();
  for(const p of positions){
    if(!Number.isInteger(p.netuid)||p.netuid<1||p.netuid>65535||seen.has(p.netuid))throw new Error('Use one position per valid subnet');
    seen.add(p.netuid);
    if(decodeAddress(p.hotkey).length!==32||decodeAddress(p.coldkey).length!==32)throw new Error('Positions require public 32-byte addresses');
  }
  return positions;
}

export async function readPositions(head,positions){
  const values=[];
  for(const position of positions){
    const args=Buffer.concat([Buffer.from(decodeAddress(position.hotkey)),Buffer.from(decodeAddress(position.coldkey)),Buffer.from([position.netuid&255,position.netuid>>8])]);
    const response=await head.call('StakeInfoRuntimeApi_get_stake_info_for_hotkey_coldkey_netuid',['0x'+args.toString('hex')]);
    const stake=decodeStake(response.result,position.netuid);
    values.push({...position,stake_rao:stake?.toString()??null});
  }
  return values;
}

export function attachReturns(result,initial,final){
  result._meta.reference_positions=initial.map((p,i)=>({...p,initial_stake_rao:p.stake_rao,final_stake_rao:final[i].stake_rao}));
  for(let i=0;i<initial.length;i++){
    const first=initial[i],last=final[i],row=result['sn'+first.netuid];
    if(!row||first.stake_rao==null||last.stake_rao==null||BigInt(first.stake_rao)===0n)continue;
    const growth=Number(BigInt(last.stake_rao))/Number(BigInt(first.stake_rao));
    row.forecast.staking_yield_pct=(growth-1)*100;
    row.forecast.total_return_pct=row.trading_price>0?(growth*row.forecast.price/row.trading_price-1)*100:null;
    if(result._meta.simulation_blocks===201600)row.yield_4wpct=row.forecast.total_return_pct;
  }
}
