#!/usr/bin/env python3
"""catch.py : wait for a live same-slot battle (dugite-bp and cardano-bp both forge slot s), then IMMEDIATELY record tips and SIGTERM-restart dugite-bp via node.sh. Writes catch-N.json pre-state. Usage: catch.py N"""
import os,re,sys,time,json,subprocess
L=os.path.dirname(os.path.abspath(__file__)); N=sys.argv[1]
DEV=os.environ["LV_LOGS"]; SOCKS=os.environ["LV_SOCKDIR"]; NODE_SH=os.environ["LV_NODE_SH"]
fb=open(DEV+"/dugite-bp.log","r",errors="replace"); fc=open(DEV+"/cardano-bp.log","r",errors="replace")
fb.seek(0,2); fc.seek(0,2)
d={};c={}; t0=time.time()
def tip(sock):
    return subprocess.run(["python3","-I",os.environ["LV_LSQ"],"tip",sock],capture_output=True,text=True,timeout=10).stdout.strip()
while time.time()-t0<1500:
    hit=None
    for ln in fb:
        m=re.search(r'TraceForgedBlock slot=(\d+) block_no=(\d+) block_hash=([0-9a-f]+)',ln)
        if m: d[int(m.group(1))]=(m.group(3),int(m.group(2)))
    for ln in fc:
        if '"TraceForgedBlock"' in ln:
            try: j=json.loads(ln)['data']; c[j['slot']]=(j['block'],j['blockNo'])
            except Exception: pass
    for s in sorted(set(d)&set(c)):
        if d[s][1]==c[s][1]: hit=s
    if hit is not None:
        t=time.time()
        pre={'slot':hit,'dugite':d[hit],'cardano':c[hit],'t_trigger':time.strftime('%FT%T',time.gmtime(t))+('%.3f'%(t%1))[1:]+'Z'}
        pre['tip_dbp_pre']=tip(SOCKS+'/dbp.sock'); pre['tip_relay_pre']=tip(SOCKS+'/relay.sock')
        OUT=os.environ["LV_OUT"]; json.dump(pre,open(f'{OUT}/catch-{N}.json','w'))
        r=subprocess.run(["bash",NODE_SH,"restart","dugite-bp",f"item8 equal-height-tips restart attempt {N} battle slot {hit}"],capture_output=True,text=True)
        pre['restart_out']=r.stdout[-400:]; pre['t_up']=time.strftime('%FT%TZ',time.gmtime())
        json.dump(pre,open(f'{OUT}/catch-{N}.json','w')); print(json.dumps(pre)); sys.exit(0)
    time.sleep(0.02)
print("no battle in 1500 s"); sys.exit(1)
