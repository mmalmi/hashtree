import { test, expect } from './fixtures';
import { gotoGitApp, useLocalRelay, ensureLoggedIn, waitForRelayConnected } from './test-utils.js';
import { getPublicKey, nip19, finalizeEvent } from 'nostr-tools';
import { FOLLOW_SECKEY } from './nostr-test-keys';
import WebSocket from 'ws';
import { writeFileSync } from 'node:fs';

test('measures first direct repository in a busy recent feed', async ({page,relayUrl}, info) => {
  test.setTimeout(150000);
  await gotoGitApp(page); await useLocalRelay(page); await ensureLoggedIn(page); await waitForRelayConnected(page);
  await page.evaluate(async pk => (await import('/src/stores/index.ts')).followPubkey(pk), getPublicKey(FOLLOW_SECKEY));
  const socket = new WebSocket(relayUrl);
  await new Promise(resolve=>socket.once('open',resolve));
  const ack = new Set<string>();
  socket.on('message', raw => { const m=JSON.parse(raw.toString()); if(m[0]==='OK' && m[2]) ack.add(m[1]); });
  const samples=[];
  const observed = new Set<string>();
  const waiters = new Map<string, () => void>();
  await page.exposeFunction('recordMeasuredRepo', (name: string) => {
    observed.add(name);waiters.get(name)?.();
  });
  await page.evaluate(() => {
    const seen=new Set<string>();
    const scan=()=>document.querySelectorAll('[data-testid="git-home-followed-repos"] a[href*="/measure-"]').forEach(a=>{
      const name=a.getAttribute('href')!.split('/').pop()!;
      if(!seen.has(name)){seen.add(name);(window as any).recordMeasuredRepo(name);}
    });
    new MutationObserver(scan).observe(document.body,{childList:true,subtree:true,attributes:true,attributeFilter:['href']});
  });
  try {
    for(let i=0;i<130;i++){
      const own=i>=120, key=own?FOLLOW_SECKEY:new Uint8Array(32).fill(1+i%12);
      const name='measure-'+i;
      const event=finalizeEvent({kind:30617,created_at:Math.floor(Date.now()/1000)-130+i,tags:[['d',name],['clone','htree://'+nip19.npubEncode(getPublicKey(key))+'/'+name]],content:''},key);
      const start=Date.now();
      socket.send(JSON.stringify(['EVENT',event]));
      if(own){
        if(!observed.has(name))await new Promise<void>((ok,fail)=>{
          const timeout=setTimeout(()=>fail(new Error('Missing direct repository '+name)),30000);
          waiters.set(name,()=>{clearTimeout(timeout);ok();});
        });
        samples.push(Date.now()-start);
      }
    }
    await expect.poll(()=>ack.size).toBe(130);
    const heap=await page.evaluate(()=>(performance as any).memory?.usedJSHeapSize);
    writeFileSync(info.outputPath('home-performance.json'),JSON.stringify({samples,heap,repositories:130}));
  } finally { socket.close(); }
});
