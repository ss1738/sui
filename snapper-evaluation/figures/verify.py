from pathlib import Path
import csv, gzip, json, statistics as st, re, hashlib, datetime, math
from collections import defaultdict,Counter
assert __debug__
import os
root=Path(__file__).resolve().parent
results=Path(os.environ.get('SNAPPER_EVIDENCE',root.parent/'evidence'))
orig=root.parent/'data'/'figure-inputs'
base=results/'baseline'
retry=base
obs=results/'observer'
def read(p):return json.loads(p.read_bytes())
def sha(p):return hashlib.sha256(p.read_bytes()).hexdigest()
def csvdata(f):return list(csv.DictReader((orig/f).open()))
def save(f,rows):
 with (root/'internal'/f).open('w') as out:
  w=csv.DictWriter(out,fieldnames=rows[0].keys()); w.writeheader();w.writerows(rows)
def stats(a):
 z=st.quantiles(a,n=100,method='inclusive')
 return [z[i-1] for i in [50,95,99]]
def verify_meta(m):
 assert len(m['members'])==4 and m['quorum']==6667 and m['driver']
def checkouts(p,valid):
 assert (p/'client.rc').read_text().strip()=='0'
 actual=dict(re.findall(r'(\d+) exit=(\d+)',(p/'shutdown.txt').read_text()))
 assert actual=={str(i):('0' if valid or i in [1,2] else '134') for i in range(4)},actual
for line in (orig/'SHA256SUMS').read_text().splitlines():
 h,f=line.split(None,1); assert sha(orig/f)==h,f
print('Original figure package checksums verified.')
cfg=results/'config.baseline.json'
san=read(results/'SANITISATION.json')
assert sha(cfg)==san['sanitised_config_sha256']
runs=csvdata('per_run.csv')
assert len(runs)==31==len({r['run'] for r in runs})
metrics=[];clients=set(); recorded=[];allcount=0;outside=0
for r in runs:
 seed=int(r['seed']); rate=int(r['rate_tps']); valid=r['valid']=='True'
 folder=(retry/'rerun/bundles' if 'rerun' in r['run'] else base/'series/bundles')/r['run']
 m=read(folder/'run_meta.json');verify_meta(read(folder/'meta.json'));checkouts(folder,valid)
 assert m['arm']=='upstream' and m['rate_tps']==rate and m['seed']==seed
 assert m['config_sha256']==san['original_config_sha256'] and m['binaries']==read(cfg)['arms'][0]['binaries']
 clients.add(m['client'])
 if (seed,rate)==(103,10): recorded.append({k:v for k,v in m.items() if k!='start_epoch'})
 sch=base/f'schedules/seed{seed}_rate{rate}/schedule.jsonl'
 assert sha(sch)==m['schedule_sha256']
 s=list(map(json.loads,sch.open()))
 with gzip.open(folder/'transactions.jsonl.gz') as f:tx=sorted(map(json.loads,f),key=lambda x:x['index'])
 assert len(tx)==len(s)==len(set(t['digest'] for t in tx))
 assert len({x[k] for x in tx for k in ('object','gas')})==2*len(tx)
 lat=[]; offsets=set()
 for i,(t,a) in enumerate(zip(tx,s)):
  assert i==a['i']==t['index'] and t['path']=='driver' and t['status_ok'] and t['quorum_effects_digest']
  assert t['t_submit_us']<t['t_quorum_us']
  offsets.add(t['t_scheduled_us']-a['t_us'])
  assert 0<=a['t_us']<150000000
  assert a['phase']==('measure' if a['t_us']>=30000000 else 'warmup')
  if a['phase']=='measure':
   lat.append((t['t_quorum_us']-t['t_submit_us'])/1000)
 assert len(offsets)==1
 if valid:outside+=sum(1 for t,a in zip(tx,s) if a['phase']=='measure' and t['t_quorum_us']>=150000000+min(offsets))
 assert len(lat)==int(r['scheduled_in_measure'])==int(r['completed_ok'])
 assert read(folder/'report.json')['valid']==valid
 v=[len(lat)/120,*stats(lat)]
 for val,key in zip(v,['goodput_tps','p50_ms','p95_ms','p99_ms']): assert abs(val-float(r[key]))<.00051
 metrics.append(dict(rate=rate,seed=seed,valid=int(valid),count=len(lat),tps=v[0],p50=v[1],p95=v[2],p99=v[3]))
 allcount+=len(tx)
assert len(clients)==1 and len(recorded)==2 and recorded[0]==recorded[1]
assert [r['seed'] for r in metrics if not r['valid']]==[103]
print('31 attempts, all records incl warmup:',allcount,'valid measurement records:',sum(x['count'] for x in metrics if x['valid']),'of these completed after window:',outside)
save('attempts.csv',metrics)
rates=[]
for r in csvdata('per_rate.csv'):
 rate=int(r['rate_tps']);sel=[x for x in metrics if x['valid'] and x['rate']==rate]
 assert sorted(x['seed'] for x in sel)==list(range(101,106))
 row={'rate':rate}
 for k,old in zip(['tps','p50','p95','p99'],['goodput_tps','p50_ms','p95_ms','p99_ms']):
  vals=[x[k] for x in sel]; mean=st.mean(vals);h=st.stdev(vals)*2.7764451052/math.sqrt(5)
  assert abs(mean-float(r[old+'_mean']))<.001 and abs(h-float(r[old+'_ci95_half']))<.01
  row[k]=mean;row[k+'_half']=h
 rates.append(row)
assert [r['rate'] for r in rates]==[10,20,50,100,200,400]
save('summary.csv',rates)
print('10 TPS p99, replacement vs original vs four unchanged seeds:',rates[0]['p99'],*[st.mean(x['p99'] for x in metrics if x['rate']==10 and (x['seed']!=103 or x['valid']==v)) for v in [0,-1]])
print('max deviation, %',max(abs(r['tps']/r['rate']-1) for r in rates)*100)
rows=[]
for run,sch in [('mix_observe_shared','sched_mix'),('allmixed_observe_shared','sched_allmixed')]:
 folder=obs/'runs'/run
 checkouts(folder,True)
 meta=read(folder/'client/meta.json');verify_meta(meta)
 schedule=obs/'schedules'/sch/'schedule.jsonl'
 assert sha(schedule)==read(folder/'run_meta.json')['schedule_sha256']
 sched=list(map(json.loads,schedule.open()))
 times=defaultdict(dict)
 for i in range(4):
  for line in (folder/f'validator_{i}.log').open(errors='replace'):
   m=re.search(r'view=(received event=certificate|committed event=ordered) tx=(\S+)',line)
   if m:
    dt=datetime.datetime.fromisoformat(line.split()[0].replace('Z','+00:00'))
    times[m[2],m[1].split('=')[1]].setdefault(i,round(dt.timestamp()*1e6))
 vals=defaultdict(list)
 tx=sorted(map(json.loads,(folder/'client/transactions.jsonl').open()),key=lambda x:x['index'])
 assert len(tx)==len(set(t['digest'] for t in tx))==len(sched)
 for i,(t,a) in enumerate(zip(tx,sched)):
  assert i==t['index']==a['i'] and t['class']==a['class'] and t['status_ok']
  c,o=[sorted(times[t['digest'],k].values())[2] for k in ('certificate','ordered')]
  for key,us in [('certificate',c-meta['unix_us_at_start']-t['t_submit_us']),('ordered',o-meta['unix_us_at_start']-t['t_submit_us']),('ordered_minus_certificate',o-c)]:
   vals[t['class'],key].append(us/1000)
 for r in csvdata('m343_certificate_vs_ordering.csv'):
  if r['run']!=run:continue
  cls,key=r['tx_class'],r['endpoint'];v=sorted(vals[cls,key]);n=len(v)
  assert n==int(r['n'])
  for q in (50,95):assert abs(v[math.ceil(q*n/100)-1]-float(r[f'p{q}_ms']))<.00051
  assert abs(max(v)-float(r['max_ms']))<.00051
  m,h,_=stats(v)
  rows.append(dict(run=run,kind=cls,event=key,n=n,p50=m,p95=h,minimum=min(v),maximum=max(v)))
  if key=='ordered_minus_certificate':print(run,cls,n,'median gap',m)
assert len(rows)==12
save('events.csv',rows)
