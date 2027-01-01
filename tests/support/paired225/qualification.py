"""Hosted, source-pinned #225 role/source/build/measurement coordinator (R4)."""
from __future__ import annotations
import hashlib, json, os, re, shutil, subprocess, sys, time, tomllib, uuid
import output_epoch, windows_env
from pathlib import Path, PurePosixPath, PureWindowsPath

ROOT=(Path(os.environ['RUNNER_TEMP']).resolve(strict=True)/'kleio225-qualified')
ROOT.mkdir(exist_ok=False)
WORKSPACE=Path(os.environ['GITHUB_WORKSPACE']).resolve(strict=True)
SOURCES={r:(WORKSPACE/name).resolve(strict=True) for r,name in [('baseline','control'),('candidate','candidate')]}
ATLAS=(WORKSPACE/'atlas-provider').resolve(strict=True)
ENGINE_HEAD='0a12522c4b25c13461dc12be95f26c050cb6f251'
HEAD=os.environ['EXPECTED_HEAD']
BASE=os.environ['EXPECTED_BASE']
if BASE!='204eb3b26a2a18879f8f5d45b265bc905ddf5f10':raise ValueError('qualification base changed: re-review needed')
if not re.fullmatch(r'[0-9a-f]{40}',HEAD):raise ValueError('unbound candidate revision')
OVERLAY=None;TREES={}
ALLOWED={'.github/workflows/rust.yml','.github/workflows/window-cost.yml','src/core/query/executor/constraints/alter_table.rs','src/core/query/executor/constraints/create_as.rs','src/core/query/executor/constraints/ddl_ops.rs',
         'src/core/query/executor/constraints/foreign_key.rs','src/core/query/executor/constraints/row_codec.rs','src/core/query/executor/constraints/sequences.rs','src/core/query/executor/constraints/validate.rs','src/core/query/executor/dml/insert.rs',
         'src/core/query/executor/dml/mutate.rs','src/core/query/executor/relational/project.rs','src/core/query/executor/relational/scan.rs','src/core/query/executor/relational/scan/values.rs','src/core/query/executor/relational/window.rs',
         'src/core/query/executor/relational/window/evaluation.rs','src/core/types/json_safe_map.rs','src/core/types/mod.rs','tests/fixtures/frames196/shared.sql','tests/fixtures/frames196/shared.txt',
         'tests/no_window_projection_225.rs','tests/parity_150_sequences_indexes.rs','tests/point_cost_225.rs','tests/support/paired225/README.md','tests/support/paired225/measure.py',
         'tests/support/paired225/output_epoch.py','tests/support/paired225/point_diagnostic.py','tests/support/paired225/qualification.py','tests/support/paired225/windows_env.py'}
PIN='35f487503a971e26cd52f9bc3444d4a88eb20421'
PROVIDERS={
 'strict_checkout.py':'b940c7f106d8b9cf576523eeea202eeb5410bbfc5deff30f705a937e06cb550e',
 'process_tree.py':'33e9ca32c2fc664885baf93833efd6e30aeace9b5be002f137ebd7d2a13fde2c',
 'darwin_process.py':'f0dd6b2036fa856e8734f82f0e2008f712fef9985196b788d25a227706811cd7',
 'windows_process.py':'1ef2482060413fa703c97b4c528ca6ce1241a8e0faccaae8627e092f147b8d07'
}

LOCKS={'baseline':'da5b233e6d64b6909222eca4c8bdaa3cae3fb25dcc7981b9200723cc2b95d336','candidate':'ace3576019bccdadab39cf88b3366f9388ae6d856a50255f94fd268d47646986'}
HARNESS=('provider_refresh_225','sequence_drop_cost_225','extended_insert_cost_225','compact_posting_cost_225','window_matrix_225','window_grouping_225')
ROLES=('baseline','candidate')
def sha(path):
 h=hashlib.sha256()
 with Path(path).open('rb') as f:
  for chunk in iter(lambda:f.read(64*1024),b''):h.update(chunk)
 return h.hexdigest()
def require(ok,msg):
 if not ok:raise ValueError(msg)
def git_raw(root,*args,env=None):
 selected=dict(os.environ if env is None else env,GIT_NO_LAZY_FETCH='1')
 return subprocess.check_output(['git','--no-replace-objects','-c','core.hooksPath=/dev/null','-C',str(root),*args],env=selected,timeout=60)
def load_providers():
 provider=ROOT/'providers';provider.mkdir()
 require(git_raw(ATLAS,'rev-parse','HEAD').decode().strip()==PIN,'Atlas provider pin drift')
 for name,digest in PROVIDERS.items():
  relative=('.github/actions/crate-release-identity/' if name=='strict_checkout.py' else 'scripts/')+name
  data=git_raw(ATLAS,'show',PIN+':'+relative)
  require(hashlib.sha256(data).hexdigest()==digest,'provider committed blob drift')
  (provider/name).write_bytes(data)
 require(set(p.name for p in provider.iterdir())==set(PROVIDERS),'unexpected provider directory entries')
 for name,digest in PROVIDERS.items():
  p=provider/name
  require(not p.is_symlink() and p.is_file() and sha(p)==digest,'provider identity drift: '+name)
 sys.path.insert(0,str(provider))
 # No stale pyc; run interpreter -B and source paths only.
 import strict_checkout,process_tree
 require(Path(strict_checkout.__file__)==provider/'strict_checkout.py','strict provider import drift')
 require(Path(process_tree.__file__)==provider/'process_tree.py','process provider import drift')
 return strict_checkout,process_tree
require(sys.dont_write_bytecode,'invoke qualification with Python -B')
strict,process_tree=load_providers()

def git(root,*args):
 return git_raw(root,*args)
def tree_records(root,commit):
 entries={}
 for item in git(root,'ls-tree','-r','-z','--full-tree',commit).split(b'\0'):
  if not item:continue
  info,path=item.split(b'\t',1)
  mode,kind,blob=info.decode().split()
  require(kind=='blob' and mode in ('100644','100755'),'invalid tracked source type')
  entries[path.decode()]=(mode,blob)
 return entries
def validate_candidate(candidate):
 strict.strict_checkout(candidate,HEAD,required=('Cargo.toml','Cargo.lock'))
 old=tree_records(candidate,ENGINE_HEAD);new=tree_records(candidate,HEAD)
 changed={k for k in set(old)|set(new) if old.get(k)!=new.get(k)}
 require(changed==ALLOWED,'qualification edits/production drift from independently reviewed engine commit')
 reviewed={'src/core/query/executor/constraints/alter_table.rs': '116b8f0db722bc73a6e93c278eb8581f024228fc', 'src/core/query/executor/constraints/create_as.rs': 'e9895a02732e58a869a07ae41d0f662339a9456b', 'src/core/query/executor/constraints/ddl_ops.rs': '4337fb2df83acc52f28e8bdbb727ce6a295ffa1a', 'src/core/query/executor/constraints/foreign_key.rs': '5c4ffe14eb265792bc05a2df2e0fd42c7752f951', 'src/core/query/executor/constraints/row_codec.rs': '50ddc0ecf768a8dc7f331b29e1603fc935af2c87', 'src/core/query/executor/constraints/sequences.rs': 'dbe5c94ce6e02d969355d0a07213a3bb96b54e6d', 'src/core/query/executor/constraints/validate.rs': '4db5f358f2f32110ff1d363a4b3077c384158c71', 'src/core/query/executor/dml/insert.rs': 'e369f020a0c1cf35d2e332dd97fa9e1c9b14d4f3', 'src/core/query/executor/dml/mutate.rs': '196be2ff69db7ff7f2aaa4f9ee47045255960b20', 'src/core/query/executor/relational/project.rs': '21ddf4cf08e099e31c5bc548237caa96aa516c95', 'src/core/query/executor/relational/scan.rs': 'a73e33a04c372b0a176f87f4af84907679c56483', 'src/core/query/executor/relational/scan/values.rs': '527a5f0ab59e9b94592719201f1ad5e220d4cf57', 'src/core/query/executor/relational/window.rs': 'ee0f8144f364126d8d2365c214e6ec51877d07f2', 'src/core/query/executor/relational/window/evaluation.rs': 'ab0d6f6ddd93ef407f47cff7d11018877369de77', 'src/core/types/json_safe_map.rs': 'f8ebb610b0d8fe0729b17ba697244c192ab5952e', 'src/core/types/mod.rs': '7775921a43dd490057638359b939b4f9ac738999', 'tests/fixtures/frames196/shared.sql': '43e7655061e883b7c3819a805fb8b56b7c7c5d2b', 'tests/fixtures/frames196/shared.txt': '83b888606b2c83eeb8be0387c8ad29b68d62e5c2', 'tests/no_window_projection_225.rs': 'f1597adf3e9df7e877f6d3238a28256ec8677530', 'tests/parity_150_sequences_indexes.rs': '008561e26216367cab5805888c3dcb94e77ccefa'}
 require(all(new[k]==('100644',v) for k,v in reviewed.items()),'unreviewed point/window optimization drift')
 require(git(candidate,'merge-base',BASE,HEAD).decode().strip()==BASE,'candidate not derived from exact qualification base')
 require(git(candidate,'rev-parse',ENGINE_HEAD+'^{tree}').decode().strip()=='73fde683f3a1cfc666a64a86cd68f468f5122f81','reviewed source identity drift')
 TREES['candidate']=git(candidate,'rev-parse','HEAD^{tree}').decode().strip()
def prepare_sources():
 global OVERLAY
 candidate=SOURCES['candidate'];baseline=SOURCES['baseline']
 validate_candidate(candidate)
 strict.strict_checkout(baseline,BASE,required=('Cargo.toml','Cargo.lock'))
 for name in HARNESS:
  path=f'tests/{name}.rs';target=baseline/path
  require(not target.exists(),'baseline overlay unexpectedly existed')
  target.write_bytes(git(candidate,'show',HEAD+':'+path))
  git(baseline,'add','--',path)
 tree=git(baseline,'write-tree').decode().strip()
 selected=dict(os.environ,GIT_AUTHOR_NAME='Kleio measurement fixture',GIT_AUTHOR_EMAIL='qualification@localhost',
               GIT_COMMITTER_NAME='Kleio measurement fixture',GIT_COMMITTER_EMAIL='qualification@localhost')
 OVERLAY=git_raw(baseline,'commit-tree',tree,'-p',BASE,'-m','Measurement-only overlay: six reviewed fixture blobs',env=selected).decode().strip()
 git(baseline,'update-ref','HEAD',OVERLAY)
 TREES['baseline']=tree
 for role in ROLES:source_identity(role)
def validate_lock(source):
 # Fail before anything can fetch: exact official registry-only lock, no
 # service-held package. The existing workspace members have no source field.
 lock=tomllib.loads((source/'Cargo.lock').read_text())
 for p in lock['package']:
  require(not p['name'].lower().startswith('apollo'),'held-provider dependency: no fetch permitted')
  if 'source' in p:
   require(p['source']=='registry+https://github.com/rust-lang/crates.io-index' and
           re.fullmatch(r'[0-9a-f]{64}',p.get('checksum','')) is not None,'nonregistry/unqualified lock input')
def source_identity(role):
 require(role in ROLES,'unknown role')
 root=SOURCES[role]
 commit=OVERLAY if role=='baseline' else HEAD
 strict.strict_checkout(root,commit,required=('Cargo.toml','Cargo.lock','rust-toolchain.toml'))
 require(git(root,'rev-parse','HEAD^{tree}').decode().strip()==TREES[role],'tree identity mismatch')
 require(sha(root/'Cargo.lock')==LOCKS[role],'locked registry identity mismatch')
 validate_lock(root)
 overlays={f'tests/{x}.rs' for x in HARNESS}
 if role=='baseline':
  require(git(root,'rev-parse',commit+'^').decode().strip()==BASE,'baseline overlay parent differs')
  old=tree_records(root,BASE); new=tree_records(root,commit)
  candidate=tree_records(SOURCES['candidate'],HEAD)
  require(set(old)^set(new)==overlays,'baseline overlay changed paths beyond six new fixtures')
  require(all(old[k]==new[k] for k in old),'baseline changed production, lock, or prior fixture')
  require(all(new[k]==candidate[k] for k in overlays),'overlay harness bytes/modes not candidate-identical')
  require(old['tests/support/thread_alloc.rs']==candidate['tests/support/thread_alloc.rs'],'allocator fixture drift')
 return {'role':role,'source_root':str(root),'checkout_commit':commit,'tree':TREES[role],
         'production_base':BASE if role=='baseline' else HEAD,'locked_sha256':LOCKS[role],
         'harness_blobs':{f:list(tree_records(root,commit)[f]) for f in sorted(overlays)},
         'toolchain_sha256':sha(root/'rust-toolchain.toml'),'atlas_provider_pin':PIN}

def write_json(path,obj):
 with Path(path).open('x',encoding='utf8') as f:json.dump(obj,f,indent=2,sort_keys=True);f.write('\n')
def read_json(path):
 return json.loads(Path(path).read_text(encoding='utf8'),object_pairs_hook=unique,parse_constant=bad_constant)
def bad_constant(value):raise ValueError('nonfinite JSON constant: '+value)
def unique(pairs):
 result={}
 for k,v in pairs:
  require(k not in result,'duplicate JSON key')
  result[k]=v
 return result

def configs(source,cargo_home):
 paths=set()
 for parent in (source,*source.parents):
  for name in ('config','config.toml'):
   p=parent/'.cargo'/name
   if p.exists():paths.add(p)
 for name in ('config','config.toml'):
  p=cargo_home/name
  if p.exists():paths.add(p)
 result={}
 for p in sorted(paths):
  require(p.resolve(strict=True)==p and not p.is_symlink(),'aliased Cargo config')
  data=tomllib.loads(p.read_text())
  require(not any(k in data for k in ('source','patch','replace','registries','build','target','profile','env')),
          'noncanonical Cargo config changes build/registry environment')
  result[str(p)]=sha(p)
 return result

def cargo_env(run,role,source):
 # Reject inherited build-affecting controls rather than silently preserving an
 # undocumented profile, compiler wrapper, config selection, or output alias.
 forbidden=[k for k in os.environ if k.startswith(('CARGO_PROFILE_','CARGO_TARGET_','CARGO_BUILD_','CARGO_ENCODED_','CARGO_REGISTRIES_','CARGO_SOURCE_','RUSTFLAGS','RUSTC','RUSTDOC','RUSTUP_TOOLCHAIN','CC_','CXX_','CFLAGS','CXXFLAGS','LDFLAGS','AR_'))]
 require(not forbidden,'unexpected Cargo/compile environment overrides: '+','.join(sorted(forbidden)))
 # Construct a minimal environment. Existing official registry cache is reused;
 # role artifact and intermediate directories are fresh and independent.
 cargo_home=Path(os.environ.get('CARGO_HOME',Path.home()/'.cargo')).resolve(strict=True)
 rustup_home=Path(os.environ.get('RUSTUP_HOME',Path.home()/'.rustup')).resolve(strict=True)
 out=(run/role/'target').resolve(strict=True)
 intermediate=(run/role/'intermediate').resolve(strict=True)
 require(out!=intermediate and not out.is_relative_to(intermediate) and not intermediate.is_relative_to(out),'role output alias')
 env={k:os.environ[k] for k in ('HOME','PATH','TMPDIR','TMP','TEMP','SYSTEMROOT','SystemRoot','USERPROFILE','LOCALAPPDATA','APPDATA','COMSPEC','ComSpec','PATHEXT','WINDIR','LANG','LC_ALL') if k in os.environ}
 env.update(CARGO_HOME=str(cargo_home),RUSTUP_HOME=str(rustup_home),CARGO_TARGET_DIR=str(out),CARGO_BUILD_BUILD_DIR=str(intermediate),
            CARGO_NET_OFFLINE='true',GIT_NO_LAZY_FETCH='1',CARGO_TERM_COLOR='never')
 env.update(windows_env.compile_environment(env));conf=configs(source,cargo_home)
 exe={name:shutil.which(name,path=env.get('PATH')) for name in ('cargo','rustc')}
 if windows_env.LINKER_KEY in env:exe['linker']=env[windows_env.LINKER_KEY]
 require(all(exe.values()),'missing pinned local toolchain')
 fingerprint={'environment_sha256':{k:hashlib.sha256(v.encode()).hexdigest() for k,v in sorted(env.items()) if k not in ('CARGO_TARGET_DIR','CARGO_BUILD_BUILD_DIR')},
              'config_sha256':conf,'toolchain_shims':{k:{'path':str(Path(v).resolve()),'sha256':sha(Path(v).resolve())} for k,v in exe.items()},
              'target_directory':str(out),'build_directory':str(intermediate)}
 return env,fingerprint

def validate_dirs(run,role,source,env,*,fresh):
 require(role in ROLES and run.resolve(strict=True)==run,'invalid exact role/run path')
 output=Path(env['CARGO_TARGET_DIR']); intermediate=Path(env['CARGO_BUILD_BUILD_DIR'])
 require(output==run/role/'target' and intermediate==run/role/'intermediate','wrong role-derived output directories')
 # Check all four actual paths without resolving away an alias.
 expected={run/r/sub for r in ROLES for sub in ('target','intermediate')}
 require(all(p.resolve(strict=True)==p for p in expected),'aliased role output directory')
 identities={(p.stat().st_dev,p.stat().st_ino) for p in expected}
 require(len(identities)==4,'cross-role directory identity alias')
 # Shared provider's actual env identity check is intentionally used, not a
 # copied path test. Its API reads caller environment; temporary overrides are
 # local to this single-threaded coordinator and restored before native launch.
 keys=('CARGO_TARGET_DIR','CARGO_BUILD_BUILD_DIR')
 saved={k:os.environ.get(k) for k in keys}
 try:
  for k in keys:os.environ[k]=env[k]
  check=strict.external_target if fresh else strict.bound_target
  check(source,output,setting=keys[0]);check(source,intermediate,setting=keys[1])
 finally:
  for k,v in saved.items():
   if v is None:os.environ.pop(k,None)
   else:os.environ[k]=v
 for p in expected:
  for q in expected-{p}:
   require(not p.is_relative_to(q),'nested role directories')

def run_identity(run):
 doc=read_json(run/'run.json')
 require(doc=={'nonce':run.name,'root':str(run.resolve()),'base':BASE,'head':HEAD,'overlay':OVERLAY,'pin':PIN},'run identity mismatch')
 require(re.fullmatch(r'[0-9a-f]{32}',run.name) is not None,'bad run nonce')
 return doc
def create_run():
 run=ROOT/'runs'/uuid.uuid4().hex
 run.mkdir(parents=True,exist_ok=False)
 for role in ROLES:
  for sub in ('target','intermediate','artifacts'):(run/role/sub).mkdir(parents=True)
 write_json(run/'run.json',{'nonce':run.name,'root':str(run.resolve()),'base':BASE,'head':HEAD,'overlay':OVERLAY,'pin':PIN})
 return run.resolve()
def workspace_feature_contract(m, root, manifest):
 # cargo metadata resolves the complete workspace even with --no-default-features.
 # The seven sample applications explicitly consume kleio's empty default marker.
 # cargo test -p kleio-db below still rejects any compiled feature whatsoever.
 rid=root['id']; declared=manifest['features']
 require(declared==root['features'] and declared=={'default':[],'rag_examples':[],'legacy_examples':[]},
         'root feature declaration changed')
 require(m['resolve']['root']==rid,'wrong metadata resolve root')
 members=set(m['workspace_members']);packages={x['id']:x for x in m['packages']}
 expected={'file_server','graphrag_demo','oxidb_datatype_constraint_tests','performance_demo',
           'simple_blog_example','todo_app','user_auth_files'}
 path_type=PureWindowsPath if re.match(r'^[A-Za-z]:[\\/]',root['manifest_path']) else PurePosixPath
 seen=set()
 for node in m['resolve']['nodes']:
  for edge in node['deps']:
   if edge['pkg']!=rid:continue
   pkg=packages[node['id']]
   require(node['id'] in members and pkg['name'] in expected and pkg['name'] not in seen,
           'unexpected workspace edge activates root feature')
   require(edge['name']=='kleio' and edge['dep_kinds']==[{'kind':None,'target':None}],
           'unexpected active root edge kind')
   deps=[d for d in pkg['dependencies'] if d['name']=='kleio-db']
   require(len(deps)==1,'ambiguous workspace root dependency')
   d=deps[0]
   require(d['source'] is None and d['kind'] is None and d['target'] is None and d['optional'] is False and
           d['rename']=='kleio' and d['uses_default_features'] is True and d['features']==[] and
           path_type(d['path'])==path_type(root['manifest_path']).parent,'unexpected root dependency features')
   seen.add(pkg['name'])
 require(seen==expected,'workspace default-feature edge coverage incomplete')
 node=[n for n in m['resolve']['nodes'] if n['id']==rid]
 require(len(node)==1 and node[0]['features']==['default'],'unexpected root metadata features')

def metadata_contract(raw,source,env):
 m=json.loads(raw,object_pairs_hook=unique,parse_constant=bad_constant)
 require(Path(m['workspace_root']).resolve()==source,'Cargo metadata workspace root drift')
 require(m['target_directory']==env['CARGO_TARGET_DIR'] and m['build_directory']==env['CARGO_BUILD_BUILD_DIR'],'effective Cargo output mismatch')
 packages=m['packages']; roots=[p for p in packages if p['name']=='kleio-db' and Path(p['manifest_path']).resolve()==source/'Cargo.toml']
 require(len(roots)==1 and roots[0]['id'] in m['workspace_members'],'wrong Cargo package identity')
 local_ids=set(m['workspace_members'])
 require(all((p.get('source')=='registry+https://github.com/rust-lang/crates.io-index') or
             (p.get('source') is None and p['id'] in local_ids and Path(p['manifest_path']).resolve().is_relative_to(source)) for p in packages),'nonregistry dependency source')
 workspace_feature_contract(m,roots[0],tomllib.loads((source/'Cargo.toml').read_text()))
 return roots[0]['id']

def artifact_identity(directory,path,*,hash_bytes=False):
 # Use the same committed no-follow file and regular/single-link policy as
 # source identity. Keep inode/mode/size/timestamps in the artifact receipt.
 directory=Path(directory);path=Path(path)
 require(path.is_absolute() and path.is_relative_to(directory) and path.resolve(strict=True)==path,'artifact path alias')
 info=path.lstat()
 require(strict._ordinary(info,False),'artifact must be regular and single-link')
 identity=list(strict._snapshot_identity(info))
 if not hash_bytes:return identity
 digest=hashlib.sha256()
 with strict._safe_file(directory,path.relative_to(directory).as_posix()) as f:
  opened=os.fstat(f.fileno())
  require(strict._ordinary(opened,False) and os.path.samestat(info,opened) and opened.st_size==info.st_size,'artifact changed before hashing')
  opened_identity=strict._snapshot_identity(opened)
  for chunk in iter(lambda:f.read(64*1024),b''):digest.update(chunk)
  require(strict._snapshot_identity(os.fstat(f.fileno()))==opened_identity,'artifact changed during hashing')
 require(list(strict._snapshot_identity(path.lstat()))==identity,'artifact changed after hashing')
 return {'file_identity':identity,'sha256':digest.hexdigest()}
def distinct_artifacts(records):
 paths=[];inodes=[]
 for record in records.values():
  paths.append(record['artifact_source']);inodes.append(tuple(record['source_identity'][:2]))
  if 'artifact_path' in record:
   paths.append(record['artifact_path']);inodes.append(tuple(record['file_identity'][:2]))
 require(len(paths)==len(set(paths)) and len(inodes)==len(set(inodes)),'duplicate executable path or filesystem identity')
def artifact_contract(lines,source,env,package_id,*,harness=HARNESS):
 records={}
 finished=False
 for line in lines.splitlines():
  if not line.strip():continue
  obj=json.loads(line,object_pairs_hook=unique,parse_constant=bad_constant)
  require(not finished,'output after Cargo build-finished')
  if obj['reason']=='build-finished':
   require(obj['success'] is True,'Cargo did not finish successfully')
   finished=True
  if obj['reason']!='compiler-artifact' or not obj.get('executable'):continue
  target=obj['target']; name=target['name']
  if name not in harness or target['kind']!=['test']:continue
  require(name not in records and obj['fresh'] is False,'duplicate/reused benchmark artifact')
  require(obj['package_id']==package_id and Path(obj['manifest_path']).resolve()==source/'Cargo.toml','artifact package mismatch')
  require(Path(target['src_path']).resolve()==source/f'tests/{name}.rs','artifact source mismatch')
  p=Path(obj['executable'])
  directory=Path(env['CARGO_BUILD_BUILD_DIR'])/'release'/'deps'
  identity=artifact_identity(directory,p)
  profile=obj['profile']
  require(profile['test'] is True and profile['opt_level']=='3' and obj['features']==[],'nonrelease or unexpected feature artifact')
  records[name]={'test':name,'artifact_source':str(p),'profile':profile,'features':obj['features'],'fresh':False,'source_identity':identity}
 require(finished and set(records)==set(harness),'incomplete Cargo benchmark artifact output')
 distinct_artifacts(records)
 return records

RUN_DEADLINE=None
def native(command,*,cwd,env,timeout,stdout_limit=32*1024*1024,stderr_limit=16*1024*1024):
 require(RUN_DEADLINE is not None,'native coordinator deadline not established')
 remaining=RUN_DEADLINE-time.monotonic()
 require(remaining>0,'overall qualification deadline expired')
 return process_tree.run(command,cwd=cwd,env=env,timeout=min(timeout,remaining),stdout_limit=stdout_limit,stderr_limit=stderr_limit)
def log_result(path,cp):
 with Path(path).open('xb') as f:f.write(cp.stdout)
 with Path(str(path)+'.stderr').open('xb') as f:f.write(cp.stderr)
 require(cp.returncode==0,'native command failed: '+str(cp.returncode))
def tool_versions(source,env):
 result={}
 for name in ('cargo','rustc'):
  cp=native([name,'-Vv'],cwd=source,env=env,timeout=15,stdout_limit=4096,stderr_limit=4096)
  require(cp.returncode==0 and not cp.stderr,'unable to verify pinned toolchain')
  raw=cp.stdout.decode('utf-8')
  require(re.search(r'^'+name+r' 1\.97\.0 ',raw,re.M) is not None,'wrong Rust/Cargo toolchain')
  result[name]=raw
 return result
def commands():
 meta=['cargo','metadata','--offline','--locked','--format-version','1','--no-default-features']
 build=['cargo','test','--offline','--locked','--release','-p','kleio-db','--no-run','--message-format=json','--no-default-features']
 for name in HARNESS:build+=['--test',name]
 return meta,build
def build_role(run,role):
 run_doc=run_identity(run); identity=source_identity(role); source=Path(identity['source_root'])
 env,inputs=cargo_env(run,role,source)
 validate_dirs(run,role,source,env,fresh=True)
 initial=output_epoch.before_metadata(run/role,env,source,strict)
 versions=tool_versions(source,env)
 rq=run/role
 meta_cmd,cmd=commands()
 fetch_env=dict(env,CARGO_NET_OFFLINE='false')
 cp=native(['cargo','fetch','--locked'],cwd=source,env=fetch_env,timeout=300)
 log_result(rq/'fetch.log',cp)
 meta=native(meta_cmd,cwd=source,env=env,timeout=120); log_result(rq/'metadata.json',meta)
 package_id=metadata_contract(meta.stdout,source,env)
 epoch=output_epoch.rotate_after_metadata(run/role,env,source,strict,initial)
 validate_dirs(run,role,source,env,fresh=True)
 cp=native(cmd,cwd=source,env=env,timeout=1200);log_result(rq/'build.jsonl',cp)
 records=artifact_contract(cp.stdout.decode('utf-8'),source,env,package_id)
 require(source_identity(role)==identity and cargo_env(run,role,source)==(env,inputs),'source/compiler inputs changed during build')
 validate_dirs(run,role,source,env,fresh=False);output_epoch.verify_epoch(run/role,env,source,strict,epoch)
 for name,record in records.items():
  src=Path(record['artifact_source']);dest=rq/'artifacts'/(name+('.exe' if os.name=='nt' else ''))
  require(not dest.exists(),'artifact destination already exists')
  origin=artifact_identity(Path(env['CARGO_BUILD_BUILD_DIR'])/'release'/'deps',src,hash_bytes=True)
  require(origin['file_identity']==record['source_identity'],'origin executable identity changed since Cargo output')
  shutil.copy2(src,dest)
  copied=artifact_identity(rq/'artifacts',dest,hash_bytes=True)
  require(copied['sha256']==origin['sha256'],'copied executable digest mismatch')
  record.update(artifact_path=str(dest),**copied)
 distinct_artifacts(records)
 receipt={'run':run_doc,'identity':identity,'output_epoch':epoch,'inputs':inputs,'versions':versions,'metadata_command':meta_cmd,
          'build_command':cmd,'fetch_command':['cargo','fetch','--locked'],'fetch_sha256':sha(rq/'fetch.log'),'fetch_stderr_sha256':sha(rq/'fetch.log.stderr'),'metadata_sha256':sha(rq/'metadata.json'),'metadata_stderr_sha256':sha(rq/'metadata.json.stderr'),
          'log_sha256':sha(rq/'build.jsonl'),'log_stderr_sha256':sha(rq/'build.jsonl.stderr'),'records':records}
 write_json(rq/'receipt.json',receipt)

def check_receipt(run,role):
 doc=run_identity(run); identity=source_identity(role); source=Path(identity['source_root'])
 env,inputs=cargo_env(run,role,source); rq=run/role; receipt=read_json(rq/'receipt.json')
 require(receipt['run']==doc and receipt['identity']==identity and receipt['inputs']==inputs,'receipt role/source/run/environment mismatch')
 validate_dirs(run,role,source,env,fresh=False);output_epoch.verify_epoch(run/role,env,source,strict,receipt['output_epoch'])
 meta_cmd,build_cmd=commands()
 require(receipt['metadata_command']==meta_cmd and receipt['build_command']==build_cmd and receipt['fetch_command']==['cargo','fetch','--locked'],'receipt command identity mismatch')
 for field,path in [('fetch_sha256','fetch.log'),('fetch_stderr_sha256','fetch.log.stderr'),('metadata_sha256','metadata.json'),('metadata_stderr_sha256','metadata.json.stderr'),('log_sha256','build.jsonl'),('log_stderr_sha256','build.jsonl.stderr')]:
  require(receipt[field]==sha(rq/path),'receipt log identity mismatch')
 package_id=metadata_contract((rq/'metadata.json').read_bytes(),source,env)
 actual=artifact_contract((rq/'build.jsonl').read_text(),source,env,package_id)
 require(set(receipt['records'])==set(actual),'receipt artifact inventory mismatch')
 for name,r in receipt['records'].items():
  p=rq/'artifacts'/(name+('.exe' if os.name=='nt' else ''))
  copied=artifact_identity(rq/'artifacts',p,hash_bytes=True)
  require(r=={**actual[name],'artifact_path':str(p),**copied},'receipt artifact path/hash/role mismatch')
  origin=artifact_identity(Path(env['CARGO_BUILD_BUILD_DIR'])/'release'/'deps',actual[name]['artifact_source'],hash_bytes=True)
  require(origin['file_identity']==r['source_identity'] and origin['sha256']==r['sha256'],'source/copy artifact drift')
 distinct_artifacts(receipt['records'])
 return receipt,env
