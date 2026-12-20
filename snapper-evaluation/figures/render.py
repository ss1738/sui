from pathlib import Path
import matplotlib as mpl
mpl.use('Agg')
import matplotlib.pyplot as plt
from matplotlib.backends.backend_pdf import PdfPages
import csv
root=Path(__file__).resolve().parent
mpl.rcParams.update({'pdf.fonttype':42,'svg.fonttype':'none','font.size':10,'axes.spines.top':False,'axes.spines.right':False,'axes.spines.left':False,'axes.edgecolor':'#a2afbe','text.color':'#182e43','axes.labelcolor':'#26475f','xtick.color':'#314e63','ytick.color':'#314e63'})
def data(name):return list(csv.DictReader((root/'internal'/name).open()))
r=data('summary.csv');s=[x for x in data('attempts.csv') if x['valid']=='1'];ev=[x for x in data('events.csv') if x['run']=='mix_observe_shared']
navy='#143351';blue='#1163a0';orange='#b34813';teal='#007966'
rates=[int(x['rate']) for x in r];x=list(range(6))
def page(i,title,subtitle):
 f=plt.figure(figsize=(10,6.45))
 def txt(x,y,t,size=10,c=navy,**kw):return f.text(x,y,t,fontsize=size,color=c,**kw)
 txt(.06,.935,'PRELIMINARY    /    '+('SUI     mainnet-v1.86.1     •     LOCAL BASELINE' if i<3 else 'SNAPPER PORT     •     OBSERVATION ONLY'),10,blue,weight='bold')
 txt(.94,.935,'0'+str(i)+'   /   03',10,ha='right',weight='bold')
 txt(.06,.853,title,19,weight='bold');txt(.06,.796,subtitle,11)
 txt(.06,.042,'4 validators   /   1 host   /   loopback',9,blue,weight='bold')
 txt(.94,.042,'Owned transfers   •   30 s warm-up, 120 s measurement' if i<3 else '574 transactions   •   20 tx/s target   •   warm-up included',9,ha='right')
 return f,txt
def axis(f,rect,ylabel,ylim):
 a=f.add_axes(rect);a.set_xticks(x,rates);a.set_xlim(-.4,5.4);a.set_ylim(*ylim);a.set_axisbelow(True);a.grid(axis='y',color='#dae4ed');a.tick_params(length=0,pad=6);a.set_ylabel(ylabel,labelpad=10)
 return a
def save(f,name):
 for ext in ('pdf','svg','png'):
  folder='share' if ext=='pdf' else 'internal'
  f.savefig(root/folder/(name+'.'+ext),dpi=300)
 pdf.savefig(f);plt.close(f)
def notes(t):
 t(.06,.166,'Markers show means across five seeds per rate. Bars show pointwise 95% Student t intervals across seeds.',9.6)
 t(.06,.123,'At 10 tx/s, seed 103 was rerun after a shutdown failure with the same binaries, schedule and configuration.',9.6)
with PdfPages(root/'Sui-preliminary-figures.pdf') as pdf:
 f,t=page(1,'Client latency by target load','From client submission to quorum-certified effects. Mean per-run p50 ranged from 183.8 to 190.7 ms.')
 a=axis(f,[.13,.31,.80,.38],'Latency (ms)',(140,300))
 for k,j,color,m in [('p50',-.095,blue,'o'),('p95',0,teal,'s'),('p99',.095,orange,'^')]:
  a.errorbar([i+j for i in x],[float(b[k]) for b in r],yerr=[float(b[k+'_half']) for b in r],fmt=m,color=color,capsize=4,markersize=7,label=k,elinewidth=1.45)
 a.set_xlabel('Target load (tx/s)',labelpad=7);a.legend(loc='lower left',bbox_to_anchor=(-.04,1.015),ncol=3,frameon=False,borderaxespad=0)
 notes(t);t(.06,.084,'Using the failed attempt instead would shift the 10 tx/s mean p99 from 225.5 to 235.5 ms.',9.6)
 save(f,'01-client-latency')
 f,t=page(2,'Successful transfers by target load','Every scheduled measurement transfer completed. Mean rates were within 1.2% of target at all six loads.')
 a=axis(f,[.12,.315,.37,.375],'Successful transfers / s',(0,460))
 a.bar(x,[float(b['tps']) for b in r],color=blue,width=.54)
 for i,b in enumerate(r):a.text(i,float(b['tps'])+12,format(float(b['tps']),'.2f'),ha='center',fontsize=9)
 b=axis(f,[.60,.315,.35,.375],'Deviation from target (%)',(-6,6))
 b.axhline(0,color=navy,linewidth=1)
 b.scatter([rates.index(int(d['rate'])) for d in s],[(float(d['tps'])/int(d['rate'])-1)*100 for d in s],s=14,color='#658299')
 b.errorbar(x,[(float(d['tps'])/int(d['rate'])-1)*100 for d in r],yerr=[float(d['tps_half'])/int(d['rate'])*100 for d in r],fmt='D',color=teal,capsize=4)
 for ax in (a,b):ax.set_xlabel('Target load (tx/s)',labelpad=7)
 t(.06,.202,'Rates count successful transfers scheduled in the 120 s window, including later completions, divided by 120 s.',9.6)
 t(.06,.162,'The Poisson schedule varies by seed. Grey dots show individual runs. This test does not establish peak capacity.',9.6)
 t(.06,.122,'Bars at left and diamonds at right show five-seed means. Whiskers show 95% Student t intervals across seeds.',9.6)
 t(.06,.082,'At 10 tx/s, seed 103 was rerun after a shutdown failure using the same binaries, schedule and configuration.',9.6)
 save(f,'02-successful-transfers')
 f,t=page(3,'Observer timing relative to ordering','The observer derives certificates from blocks. These timestamps do not measure an execution speedup.')
 a=f.add_axes([.22,.315,.56,.37]);a.grid(axis='x',color='#dae4ed');a.set_axisbelow(True);a.set_xlim(100,225);a.set_ylim(-.6,2.6)
 labels=[]
 for i,c in enumerate(['mixed','shared','owned']):
  q={z['event']:z for z in ev if z['kind']==c};g=q['ordered_minus_certificate'];labels.append(f"{c.title()}  (n = {g['n']})")
  for k,v,m,col,label in [('certificate',.11,'o',blue,'Derived certificate'),('ordered',-.11,'s',orange,'Ordering commit')]:
   lo,hi=[float(q[k][j]) for j in ['p50','p95']]
   a.plot([lo,hi],[i+v]*2,color=col,lw=1.2);a.plot(lo,i+v,m,color=col,ms=7,label=label if i==0 else None);a.plot(hi,i+v,m,mec=col,mfc='white',ms=7)
  t(.89,.315+.37*(i+.6)/3.2,f"{float(g['p50']):.1f} ms",12,ha='center',va='center',weight='bold')
 t(.89,.716,'Median gap',10,ha='center',weight='bold')
 a.set_yticks([0,1,2],labels);a.tick_params(length=0,pad=8);a.set_xlabel('Time from submission to third validator log (ms)',labelpad=8)
 a.legend(loc='lower left',bbox_to_anchor=(-.06,1.015),ncol=2,frameon=False,borderaxespad=0)
 t(.06,.201,'Filled markers show p50 and open markers p95. The median gap uses paired times for each transaction.',9.7)
 t(.06,.161,'For each event we used the third of four validator log times. The third validator can differ between events.',9.7)
 t(.06,.121,'For shared and mixed calls, the observer tracked owned inputs only, including gas. Mixed calls also moved a coin.',9.7)
 t(.06,.081,'No fast decision for shared or mixed calls. No early execution or sequential comparator in this run.',9.7)
 save(f,'03-observer-timing')
