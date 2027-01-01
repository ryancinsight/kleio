"""Strict separated libtest parsing and paired source-bound qualification."""
from __future__ import annotations
import json,re,statistics,time,sys
from pathlib import Path
import qualification as q
B,C=q.ROLES
CASES=[
 ('provider_refresh_225','warmed_vector_dispatch_cost','provider_dot',{'n':[31,257,4097]},16),
 ('sequence_drop_cost_225','sequence_drop_cost','sequence_drop',{'rows':[256,2048]},6),
 ('extended_insert_cost_225','extended_insert_cost','extended_insert',{'rows':[256,2048]},2),
 ('extended_insert_cost_225','materialized_select_trigger_cost','select_trigger',{'rows':[128,512]},8),
 ('compact_posting_cost_225','compact_posting_cost','posting',{'rows':[128,512]},16),
 ('window_matrix_225','window_matrix_cost','window_matrix',{'n':[128,1024,4096]},16),
 ('window_grouping_225','window_grouping_cost','window_groups',{'n':[128,1024,4096],'groups':[1,8,'n']},16),
]
ORDER=(B,C,C,B,C,B,B,C)
def scenarios(params):
 if 'groups' in params:
  return {tuple(sorted((('n',n),('groups',n if g=='n' else g)))) for n in params['n'] for g in params['groups']}
 key,vals=next(iter(params.items()));return {((key,n),) for n in vals}
def passed(cp,case):
 q.require(cp.returncode==0,'libtest exited unsuccessfully')
 lines=[s for s in cp.stdout.decode('utf-8').splitlines() if s]
 q.require(len(lines)==3 and lines[0]=='running 1 test' and lines[1]==f'test {case} ... ok'
           and re.fullmatch(r'test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured; [0-9]+ filtered out; finished in [0-9]+\.[0-9]+s',lines[2]) is not None,
           'unexpected libtest result or extraneous stdout')
def parse(cp,case,prefix,params,count):
 passed(cp,case)
 keys=list(params)+['sample','ns','calls','bytes']
 pattern=re.compile(re.escape(prefix)+''.join(' '+re.escape(key)+r'=([0-9]+)' for key in keys))
 expected={(scenario,j) for scenario in scenarios(params) for j in range(count)}
 actual={}
 for line in cp.stderr.decode('utf-8').splitlines():
  match=pattern.fullmatch(line)
  q.require(match is not None,'unexpected/partial benchmark line')
  f={key:int(v) for key,v in zip(keys,match.groups(),strict=True)}
  scenario=tuple(sorted((key,f[key]) for key in params));token=(scenario,f['sample'])
  q.require(token in expected and token not in actual,'duplicate or unexpected benchmark observation')
  q.require(f['ns']>0,'nonpositive duration')
  actual[token]=f
 q.require(set(actual)==expected,'missing benchmark observations')
 return actual
def measurements(run):
 receipts={};envs={}
 for role in q.ROLES:
  receipts[role],envs[role]=q.check_receipt(run,role)
  actual=q.tool_versions(Path(receipts[role]['identity']['source_root']),envs[role])
  q.require(actual==receipts[role]['versions'],'effective compiler changed after build')
 old,new=receipts[B],receipts[C]
 q.require(old['versions']==new['versions'],'toolchain mismatch')
 def shared(x):return {k:v for k,v in x['inputs'].items() if k not in ('target_directory','build_directory')}
 q.require(shared(old)==shared(new),'compile environment/config mismatch')
 q.distinct_artifacts({(role,name):rec for role,receipt in receipts.items() for name,rec in receipt['records'].items()})
 for name in q.HARNESS:
  b,c=old['records'][name],new['records'][name]
  q.require(b['sha256']!=c['sha256'] and b['profile']==c['profile'] and b['features']==c['features'],'artifact role/profile mismatch')
 out=run/'measurements';out.mkdir(exist_ok=False)
 def invoke(role,test,case,ignored,log):
  rec=receipts[role]['records'][test]
  path=Path(rec['artifact_path'])
  q.require(q.artifact_identity(run/role/'artifacts',path,hash_bytes=True)=={'file_identity':rec['file_identity'],'sha256':rec['sha256']},'artifact drift immediately before execution')
  argv=[str(path),case,'--exact','--nocapture','--test-threads=1']
  if ignored:argv+=['--ignored']
  cp=q.native(argv,cwd=Path(receipts[role]['identity']['source_root']),env=envs[role],timeout=180,stdout_limit=32*1024,stderr_limit=256*1024)
  q.log_result(out/log,cp)
  return cp
 control='thread_alloc::nested_shrink_charges_the_full_target_once'
 for test in q.HARNESS:
  for role in q.ROLES:
   cp=invoke(role,test,control,False,f'{test}-{role}-allocator-control.stdout')
   passed(cp,control);q.require(not cp.stderr,'unexpected allocator witness stderr')
 rows=[]
 for test,case,prefix,params,count in CASES:
  for seq,role in enumerate(ORDER):
   cp=invoke(role,test,case,True,f'{case}-{seq}-{role}.stdout')
   for (scenario,sample),f in parse(cp,case,prefix,params,count).items():
    rows.append(dict(case=case,seq=seq,role=role,scenario=dict(scenario),sample=sample,ns=f['ns'],calls=f['calls'],bytes=f['bytes']))
 result,failures=summarize(rows)
 for role in q.ROLES:
  checked,_=q.check_receipt(run,role)
  q.require(checked==receipts[role],'measurement receipt changed during qualification')
 q.write_json(out/'rows.json',rows);q.write_json(out/'summary.json',result);q.write_json(out/'regressions.json',failures)
 for row in result:print(row,flush=True)
 q.require(not failures,'performance regression: no gate relaxation')
def summarize(rows):
 summary=[];failures=[]
 for _,case,__,params,count in CASES:
  for scenario in sorted(scenarios(params)):
   def vals(role,seq=None):
    v=[x for x in rows if x['case']==case and x['role']==role and tuple(sorted(x['scenario'].items()))==scenario and (seq is None or seq==x['seq'])]
    q.require(len(v)==(count if seq is not None else count*4),'incorrect sample cardinality')
    return v
   med={k:{r:statistics.median(x[k] for x in vals(r)) for r in q.ROLES} for k in ('ns','calls','bytes')}
   ratios=[]
   for i,j in ((0,1),(3,2),(5,4),(6,7)):
    b=statistics.median(x['ns'] for x in vals(B,i));c=statistics.median(x['ns'] for x in vals(C,j));ratios.append(c/b)
   # Preserve the existing hosted raw median gate in addition to paired ratios.
   raw_ratio=med['ns'][C]/med['ns'][B];pair_ratio=statistics.median(ratios)
   row=dict(case=case,scenario=dict(scenario),samples_per_role=count*4,median=med,
            raw_runtime_ratio=raw_ratio,paired_runtime_ratios=ratios,median_paired_runtime_ratio=pair_ratio)
   if raw_ratio>1.10 or pair_ratio>1.10 or any(med[k][C]>med[k][B] for k in ('calls','bytes')):failures.append(row)
   summary.append(row)
 return summary,failures
def main():
 q.RUN_DEADLINE=time.monotonic()+7200
 q.prepare_sources()
 run=q.create_run()
 print(str(run),flush=True)
 for role in q.ROLES:q.build_role(run,role)
 measurements(run)
if __name__=='__main__':main()
