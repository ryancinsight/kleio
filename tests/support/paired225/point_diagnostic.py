"""Diagnostic three-role point batches; does not replace the original 10% gate."""
import json, os, statistics, time
from pathlib import Path
import qualification as q
import measure as m
import output_epoch

PROVIDER='b65224058783b4d6eb1c35a9dbf521d943bd1e1e'
REVISIONS={'baseline':q.BASE,'provider':PROVIDER,'candidate':q.HEAD}
LOCKS={**q.LOCKS,'provider':'b43db9719ca90fc543f10e665eb3979cb3e1eda612095bd3e9b920f006ede7ff'}
TEST='point_cost_225'
CASE='point_batch_cost_225'
FIXTURE=f'tests/{TEST}.rs'
ORDER=('baseline','provider','candidate','candidate','provider','baseline',
       'candidate','provider','baseline','baseline','provider','candidate')

def prepare(root,role,source):
    commit=REVISIONS[role]
    q.git_raw(root,'clone','--no-local','--no-hardlinks','--no-checkout',str(q.SOURCES['candidate']),str(source))
    q.git_raw(source,'checkout','--detach',commit)
    q.strict.strict_checkout(source,commit,required=('Cargo.toml','Cargo.lock'))
    # Provider-only role is the exact first coherent registry refresh,
    # not a reconstruction by modifying versions on a later engine.
    if role=='provider':
        q.require(q.git_raw(source,'rev-parse',commit+'^{tree}').decode().strip()=='b8e5324ebc3203f2cf698e0e0c8cec7bab4b6779','provider role source drift')
    q.require(q.sha(source/'Cargo.lock')==LOCKS[role],'diagnostic lock drift')
    q.validate_lock(source)
    if role=='candidate':q.validate_candidate(source)
    if role!='candidate':
        target=source/FIXTURE
        q.require(not target.exists(),'unexpected prior diagnostic fixture')
        target.write_bytes(q.git_raw(q.SOURCES['candidate'],'show',q.HEAD+':'+FIXTURE))
        q.git_raw(source,'add','--',FIXTURE)
        tree=q.git_raw(source,'write-tree').decode().strip()
        env=dict(os.environ,GIT_AUTHOR_NAME='Kleio measurement fixture',GIT_AUTHOR_EMAIL='qualification@localhost',
                 GIT_COMMITTER_NAME='Kleio measurement fixture',GIT_COMMITTER_EMAIL='qualification@localhost')
        overlay=q.git_raw(source,'commit-tree',tree,'-p',commit,'-m','Measurement-only point fixture',env=env).decode().strip()
        q.git_raw(source,'update-ref','HEAD',overlay)
        old=q.tree_records(source,commit);new=q.tree_records(source,overlay)
        q.require(set(new)-set(old)=={FIXTURE} and all(new[k]==v for k,v in old.items()),'point overlay modified old source')
        q.require(new[FIXTURE]==q.tree_records(q.SOURCES['candidate'],q.HEAD)[FIXTURE],'fixture not candidate-identical')
        commit=overlay
    q.strict.strict_checkout(source,commit,required=('Cargo.toml','Cargo.lock',FIXTURE))
    return commit

def ensure_dirs(root,role,source,env,fresh):
    q.require(role in REVISIONS and root.resolve(strict=True)==root and
              source==root/role/'source' and source.resolve(strict=True)==source,
              'diagnostic source role path mismatch')
    output=Path(env['CARGO_TARGET_DIR']);intermediate=Path(env['CARGO_BUILD_BUILD_DIR'])
    q.require(output==root/role/'target' and intermediate==root/role/'intermediate',
              'diagnostic output pair differs from role')
    paths={root/r/sub for r in REVISIONS for sub in ('target','intermediate')}
    q.require(all(p.resolve(strict=True)==p for p in paths),'diagnostic output path alias')
    identities={(p.stat().st_dev,p.stat().st_ino) for p in paths}
    q.require(len(identities)==6,'diagnostic role output identity alias')
    q.require(all(not p.is_relative_to(other) for p in paths for other in paths-{p}),
              'nested diagnostic output directories')
    keys=('CARGO_TARGET_DIR','CARGO_BUILD_BUILD_DIR')
    saved={k:os.environ.get(k) for k in keys}
    try:
        for k in keys:os.environ[k]=env[k]
        check=q.strict.external_target if fresh else q.strict.bound_target
        for k in keys:check(source,Path(env[k]),setting=k)
    finally:
        for k,v in saved.items():
            if v is None:os.environ.pop(k,None)
            else:os.environ[k]=v

def diagnostic_command():
    return ['cargo','test','--offline','--locked','--release','-p','kleio-db','--no-run','--message-format=json','--no-default-features','--test',TEST]

def build(root,role):
    rq=root/role
    source=rq/'source';commit=prepare(root,role,source)
    env,inputs=q.cargo_env(root,role,source)
    ensure_dirs(root,role,source,env,True)
    initial=output_epoch.before_metadata(rq,env,source,q.strict)
    versions=q.tool_versions(source,env)
    q.log_result(rq/'fetch.log',q.native(['cargo','fetch','--locked'],cwd=source,env=dict(env,CARGO_NET_OFFLINE='false'),timeout=300))
    meta=q.native(['cargo','metadata','--offline','--locked','--format-version','1','--no-default-features'],cwd=source,env=env,timeout=120)
    q.log_result(rq/'metadata.json',meta)
    pkg=q.metadata_contract(meta.stdout,source,env)
    epoch=output_epoch.rotate_after_metadata(rq,env,source,q.strict,initial)
    ensure_dirs(root,role,source,env,True)
    cmd=diagnostic_command()
    cp=q.native(cmd,cwd=source,env=env,timeout=1200)
    q.log_result(rq/'build.jsonl',cp)
    # Reuse the exact same artifact contract, selecting the one diagnostic
    # test instead of the six paired-release targets.
    record=q.artifact_contract(cp.stdout.decode('utf-8'),source,env,pkg,harness=(TEST,))[TEST]
    q.strict.strict_checkout(source,commit,required=('Cargo.toml','Cargo.lock',FIXTURE))
    q.require(q.sha(source/'Cargo.lock')==LOCKS[role],'diagnostic lock changed')
    ensure_dirs(root,role,source,env,False)
    output_epoch.verify_epoch(rq,env,source,q.strict,epoch)
    p=Path(record['artifact_source'])
    artifact=q.artifact_identity(Path(env['CARGO_BUILD_BUILD_DIR'])/'release'/'deps',p,hash_bytes=True)
    q.require(artifact['file_identity']==record['source_identity'],'diagnostic executable identity drift')
    receipt={'role':role,'engine':REVISIONS[role],'checkout':commit,'lock':LOCKS[role],
             'tree':q.git_raw(source,'rev-parse','HEAD^{tree}').decode().strip(),'source':str(source),
             'output_epoch':epoch,'inputs':inputs,'versions':versions,'command':cmd,'metadata_sha256':q.sha(rq/'metadata.json'),
             'metadata_stderr_sha256':q.sha(rq/'metadata.json.stderr'),'fetch_sha256':q.sha(rq/'fetch.log'),
             'fetch_stderr_sha256':q.sha(rq/'fetch.log.stderr'),'build_sha256':q.sha(rq/'build.jsonl'),
             'build_stderr_sha256':q.sha(rq/'build.jsonl.stderr'),'record':record,'artifact':artifact}
    q.write_json(rq/'receipt.json',receipt)
    return receipt,env

def verify_role(root,r,env):
    role=r['role'];source=Path(r['source']);rq=root/role
    ensure_dirs(root,role,source,env,False)
    output_epoch.verify_epoch(rq,env,source,q.strict,r['output_epoch'])
    q.require(r['engine']==REVISIONS[role] and r['lock']==LOCKS[role],'diagnostic role revision mismatch')
    q.strict.strict_checkout(source,r['checkout'],required=('Cargo.toml','Cargo.lock',FIXTURE))
    q.require(q.sha(source/'Cargo.lock')==r['lock'] and
              q.git_raw(source,'rev-parse','HEAD^{tree}').decode().strip()==r['tree'],'diagnostic source changed')
    current_env,inputs=q.cargo_env(root,role,source)
    q.require(current_env==env and inputs==r['inputs'],'diagnostic configuration/environment drift')
    q.require(q.tool_versions(source,current_env)==r['versions'],'diagnostic compiler drift')
    q.require(q.read_json(rq/'receipt.json')==r and r['command']==diagnostic_command(),'diagnostic receipt/command changed')
    for field,path in [('metadata_sha256','metadata.json'),('metadata_stderr_sha256','metadata.json.stderr'),
                       ('fetch_sha256','fetch.log'),('fetch_stderr_sha256','fetch.log.stderr'),
                       ('build_sha256','build.jsonl'),('build_stderr_sha256','build.jsonl.stderr')]:
        q.require(q.sha(rq/path)==r[field],'diagnostic command evidence drift')
    pkg=q.metadata_contract((rq/'metadata.json').read_bytes(),source,current_env)
    actual=q.artifact_contract((rq/'build.jsonl').read_text(),source,current_env,pkg,harness=(TEST,))[TEST]
    q.require(actual==r['record'],'diagnostic artifact report changed')
    p=Path(actual['artifact_source'])
    q.require(q.artifact_identity(Path(env['CARGO_BUILD_BUILD_DIR'])/'release'/'deps',p,hash_bytes=True)==r['artifact'],
              'diagnostic executable mutated after measurement')

def call(r,env,case,ignored):
    p=Path(r['record']['artifact_source'])
    q.require(q.artifact_identity(Path(env['CARGO_BUILD_BUILD_DIR'])/'release'/'deps',p,hash_bytes=True)==r['artifact'],'diagnostic artifact changed')
    argv=[str(p),case,'--exact','--nocapture','--test-threads=1']
    if ignored:argv+=['--ignored']
    return q.native(argv,cwd=r['source'],env=env,timeout=180,stdout_limit=32768,stderr_limit=262144)

def summarize(rows):
    actual={(x['seq'],x['role'],x['n'],x['sample']) for x in rows}
    expected={(seq,role,n,sample) for seq,role in enumerate(ORDER) for n in (1024,8192) for sample in range(8)}
    q.require(len(rows)==len(actual) and actual==expected,'diagnostic observation coverage mismatch')
    summary=[]
    for n in (1024,8192):
        values={role:{key:statistics.median(x[key] for x in rows if x['role']==role and x['n']==n)
                      for key in ('ns','calls','bytes')} for role in REVISIONS}
        triplets=[]
        for first in range(0,len(ORDER),3):
            per_role={}
            for role in REVISIONS:
                samples=[x for x in rows if x['role']==role and x['n']==n and first<=x['seq']<first+3]
                q.require(len(samples)==8,'diagnostic triplet incomplete')
                per_role[role]={key:statistics.median(x[key] for x in samples) for key in ('ns','calls','bytes')}
            triplets.append({'order':ORDER[first:first+3],'medians':per_role,
                             'candidate_over_baseline':per_role['candidate']['ns']/per_role['baseline']['ns'],
                             'provider_over_baseline':per_role['provider']['ns']/per_role['baseline']['ns'],
                             'candidate_over_provider':per_role['candidate']['ns']/per_role['provider']['ns']})
        summary.append({'n':n,'iterations':2048,'medians':values,'triplets':triplets,
                        'candidate_over_baseline':values['candidate']['ns']/values['baseline']['ns'],
                        'provider_over_baseline':values['provider']['ns']/values['baseline']['ns'],
                        'candidate_over_provider':values['candidate']['ns']/values['provider']['ns'],
                        'paired_ratio_medians':{key:statistics.median(t[key] for t in triplets) for key in
                                                ('candidate_over_baseline','provider_over_baseline','candidate_over_provider')}})
    return summary

def main():
    q.RUN_DEADLINE=time.monotonic()+1800
    root=q.ROOT/'point-diagnostic';root.mkdir()
    for role in REVISIONS:
        for sub in ('target','intermediate','artifacts'):(root/role/sub).mkdir(parents=True)
    # This workflow's candidate checkout contains its own existing cargo
    # target from the original comparison. Create separate clean clones for
    # every diagnostic role; no source bytes or output directories reused.
    roles={role:build(root,role) for role in REVISIONS}
    records={r:x[0]['record'] for r,x in roles.items()}
    q.distinct_artifacts(records)
    q.require(len({x[0]['artifact']['sha256'] for x in roles.values()})==3,'diagnostic executable identities not distinct')
    profiles=[(x[0]['record']['profile'],x[0]['record']['features'],x[0]['versions']) for x in roles.values()]
    q.require(all(x==profiles[0] for x in profiles),'diagnostic profiles/toolchains differ')
    shared=[{k:v for k,v in r['inputs'].items() if k not in ('target_directory','build_directory')} for r,_ in roles.values()]
    q.require(all(x==shared[0] for x in shared),'diagnostic effective build inputs differ')
    for role,(r,env) in roles.items():
        verify_role(root,r,env)
        cp=call(r,env,'thread_alloc::nested_shrink_charges_the_full_target_once',False)
        q.log_result(root/f'{role}-allocator.stdout',cp)
        m.passed(cp,'thread_alloc::nested_shrink_charges_the_full_target_once')
    rows=[]
    for seq,role in enumerate(ORDER):
        r,env=roles[role]
        cp=call(r,env,CASE,True)
        q.log_result(root/f'{seq}-{role}.stdout',cp)
        for (_,sample),f in m.parse(cp,CASE,'point_batch',{'n':[1024,8192]},8).items():
            rows.append({'role':role,'seq':seq,'sample':sample,**f})
    q.write_json(root/'rows.json',rows)
    summary=summarize(rows)
    for r,env in roles.values():verify_role(root,r,env)
    q.write_json(root/'summary.json',summary)
    print(json.dumps(summary,indent=2),flush=True)
    # Diagnostic evidence explains role/dispersion, never substitutes for the
    # original window comparator's independent 10% and allocation gates.
if __name__=='__main__':main()
