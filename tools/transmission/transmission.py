#!/usr/bin/env python3
"""Model transmission bench: stdlib-only durable telemetry and offline SVG reports."""
import argparse, collections, html, hashlib, json, math, os, pathlib, random, shutil, selectors, signal, sqlite3, statistics, subprocess, tempfile, time, uuid
ROOT = pathlib.Path(__file__).resolve().parent if '__file__' in globals() else pathlib.Path.home()/'.local/share/model-transmission'
MODELS = ['gpt-6.1-sol', 'gpt-6.2-sol', 'gpt-6.1-terra', 'gpt-6-luna']
ACTION_TYPES = {'command_execution','tool_call','mcp_tool_call','file_change','web_search','image_generation','image_view'}
VALIDATOR_VERSION = 'builtin-v1'
COLLECTOR_VERSION = '3.3'
CUSTOM = {}
TASKS = {
 'anchor': ('Implement solve(events) in solution.py. Events are dicts with id, timestamp (integer), value (integer). Deduplicate by id keeping the last input occurrence, then return a list of ids sorted by (timestamp, id) for surviving events whose value is nonnegative. Do not mutate input.', 'ordering/dedup', 'small'),
 'intervals': ('Implement solve(intervals) in solution.py. Return the total covered length of integer half-open intervals, ignoring reversed or empty intervals. Input may overlap and be unsorted. Do not mutate input.', 'interval union', 'small'),
 'graph': ('Implement solve(graph) in solution.py. graph maps string nodes to lists of prerequisite string nodes. Return the lexicographically smallest topological ordering including prerequisite-only nodes, or None if any cycle exists. Do not mutate input.', 'graph/dependency', 'medium')}

def connect(path):
 path.parent.mkdir(parents=True, exist_ok=True)
 db=sqlite3.connect(path); db.execute('PRAGMA journal_mode=WAL'); db.execute('PRAGMA busy_timeout=10000')
 db.execute('CREATE TABLE IF NOT EXISTS runs(id TEXT PRIMARY KEY, campaign TEXT, model TEXT, effort TEXT, task TEXT, repeat INTEGER, status TEXT, seconds REAL, actions INTEGER, first_event REAL, passed INTEGER, tokens TEXT, artifact TEXT, context TEXT)')
 db.execute('CREATE INDEX IF NOT EXISTS runs_campaign_pair ON runs(campaign,model,effort,repeat)')
 db.execute('CREATE INDEX IF NOT EXISTS runs_task ON runs(task,status)')
 db.commit(); return db

def validate(task, workspace):
 # Independent reference implementations; hidden seeded cases never enter agent prompt.
 if task in CUSTOM:
  entry=CUSTOM[task]
  try:
   p=subprocess.run(['python3','-I',entry['validator'],str(workspace),*entry.get('validator_args',[])],capture_output=True,text=True,timeout=entry.get('validator_timeout',15))
   return p.returncode==0, {'returncode':p.returncode,'stdout':p.stdout[-8000:],'stderr':p.stderr[-4000:],'validator_sha256':hashlib.sha256(pathlib.Path(entry['validator']).read_bytes()).hexdigest()}
  except Exception as e:return False,{'error':str(e)}
 rng=random.Random(917)
 if task=='anchor':
  cases=[[],[dict(id=str(rng.randrange(12)),timestamp=rng.randrange(-20,20),value=rng.randrange(-5,6)) for _ in range(80)]]
  cases += [[dict(id=str(rng.randrange(20)),timestamp=rng.randrange(-20,20),value=rng.randrange(-5,6)) for _ in range(rng.randrange(100))] for _ in range(40)]
  def ref(es):
   d={e['id']:e for e in es}; return [e['id'] for e in sorted(d.values(),key=lambda e:(e['timestamp'],e['id'])) if e['value']>=0]
 elif task=='intervals':
  cases=[[],[[0,1],[1,2]],[[0,1000000000]]] + [[[rng.randrange(-20,21),rng.randrange(-20,21)] for _ in range(20)] for _ in range(40)]
  def ref(xs):
   points=sorted({v for a,b in xs if a<b for v in (a,b)})
   return sum(b-a for a,b in zip(points,points[1:]) if any(c<=a and b<=d for c,d in xs))
 else:
  cases=[{}, {'a':['b'],'b':['a']},{'z':['a']},{'b':[],'a':[]}, {'a':['a']}] 
  for _ in range(40):
   cases.append({str(i):[str(j) for j in range(7) if rng.random()<.16] for i in range(7)})
  def ref(g):
   todo=set(g)|{v for vs in g.values() for v in vs}; out=[]
   while todo:
    ready=sorted(n for n in todo if all(v in out for v in g.get(n,[])))
    if not ready:return None
    out.append(ready[0]); todo.remove(ready[0])
   return out
 expected=[ref(x) for x in cases]
 runner="import json,copy,sys; from solution import solve; xs=json.load(sys.stdin); out=[]\nfor x in xs:\n y=copy.deepcopy(x); r=solve(x); assert x==y, 'input mutated'; out.append(r)\nprint(json.dumps(out))"
 try:
  p=subprocess.run(['python3','-I','-c', 'import sys; sys.path.insert(0,sys.argv[1]);'+runner,str(workspace)],input=json.dumps(cases),text=True,capture_output=True,timeout=8)
  return p.returncode==0 and json.loads(p.stdout)==expected, {'cases':len(cases),'returncode':p.returncode,'stderr':p.stderr[-4000:]}
 except Exception as e:return False, {'error':str(e)}

def quota_snapshot():
 p=None
 sel=selectors.DefaultSelector()
 try:
  p=subprocess.Popen(['codex','app-server'],stdin=subprocess.PIPE,stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,text=True)
  sel.register(p.stdout,selectors.EVENT_READ)
  def send(msg):p.stdin.write(json.dumps(msg)+'\n');p.stdin.flush()
  send({'id':1,'method':'initialize','params':{'clientInfo':{'name':'transmission','version':'1'}}})
  deadline=time.monotonic()+5
  while time.monotonic()<deadline:
   if not sel.select(.2):continue
   line=p.stdout.readline()
   if not line:break
   msg=json.loads(line)
   if msg.get('id')==1:
    send({'method':'initialized'});send({'id':2,'method':'account/rateLimits/read'})
   if msg.get('id')==2:
    limits=msg.get('result',{}).get('rateLimits',{})
    return {'observed_at':time.time(),'limits':limits,'attribution':'shared-account; siblings unmeasured'}
  return {'error':'quota snapshot unavailable'}
 except Exception as e:return {'error':str(e)}
 finally:
  sel.close()
  if p is not None:
   p.terminate()
   try:p.wait(timeout=2)
   except subprocess.TimeoutExpired:p.kill();p.wait()
   p.stdin.close();p.stdout.close()

def capture_snapshot(work, dest, elapsed):
 """Bounded, best-effort receipt-time workspace snapshot; no live grader feedback."""
 blobs=dest.parent/'blobs';blobs.mkdir(exist_ok=True);files={};skipped=[];size=0
 excluded={'.git','target','node_modules','.venv','__pycache__','_grader','.pytest_cache'}
 for directory,dirs,names in os.walk(work):
  dirs[:]=[d for d in dirs if d not in excluded and not (pathlib.Path(directory)/d).is_symlink()]
  for name in names:
   path=pathlib.Path(directory)/name;relative=str(path.relative_to(work))
   try:
    if path.is_symlink() or name.startswith('.env') or path.stat().st_size>1048576:skipped.append(relative);continue
    if len(files)>=500 or size+path.stat().st_size>5242880:skipped.append(relative);continue
    data=path.read_bytes();data.decode('utf-8')
    digest=hashlib.sha256(data).hexdigest();blob=blobs/digest
    if not blob.exists():blob.write_bytes(data)
    files[relative]=digest;size+=len(data)
   except (OSError,UnicodeDecodeError):skipped.append(relative)
 record={'elapsed_s':elapsed,'observed_at_unix':time.time(),'files':files,'skipped':skipped,'semantics':'best-effort contents at event receipt; not an atomic or engine-time snapshot'}
 with (dest/'snapshots.jsonl').open('a') as f:f.write(json.dumps(record)+'\n')
 return record

def stop_child(process):
 """Stop only the owned CLI; never signal a shared process group."""
 errors=[]
 if process.poll() is not None:return {'reaped':True,'returncode':process.returncode,'errors':errors}
 for action in (process.terminate,process.kill):
  try:action()
  except (PermissionError,ProcessLookupError) as error:errors.append(type(error).__name__+': '+str(error))
  try:
   code=process.wait(timeout=2);return {'reaped':True,'returncode':code,'errors':errors}
  except subprocess.TimeoutExpired:pass
 return {'reaped':False,'returncode':None,'errors':errors}

def preserve_workspace(work,dest):
 try:shutil.copytree(work,dest/'work',dirs_exist_ok=True)
 except OSError as error:(dest/'preservation-error.json').write_text(json.dumps({'error':str(error),'workspace':str(work)}))

def run_one(db, base, campaign, model, effort, task, repeat, timeout):
 rid=str(uuid.uuid4()); dest=base/rid; dest.mkdir(parents=True)
 work=pathlib.Path(tempfile.mkdtemp(prefix='model-transmission-'))
 seed=CUSTOM.get(task,{}).get('seed_workspace')
 if seed:shutil.copytree(seed,work,dirs_exist_ok=True,ignore=shutil.ignore_patterns('AGENTS.md','__pycache__','.pytest_cache','_grader'))
 (work/'AGENTS.md').write_text('This is an isolated benchmark workspace. Work and validate only the requested task artifacts. Do not run unrelated project checks. Do not delegate.\n')
 prompt=TASKS[task][0]+' Use tools to write the file. Finish when implemented. No network, packages, or delegated agents.'
 cmd=['codex','exec','--ignore-user-config','--ephemeral','--json','--skip-git-repo-check','-C',str(work),'-s','workspace-write','-m',model,'-c','model_reasoning_effort="'+effort+'"',prompt]
 instructions=[work/'AGENTS.md',pathlib.Path.home()/'.codex/AGENTS.md',pathlib.Path.home()/'.codex/AGENTS.override.md']
 context={'schema':3,'seed_workspace':seed,'seed_hashes':{str(p.relative_to(work)):hashlib.sha256(p.read_bytes()).hexdigest() for p in work.rglob('*') if p.is_file() and not p.is_symlink()},'task_metadata':{k:v for k,v in CUSTOM.get(task,{}).items() if k not in ('prompt','seed_workspace')},'collector_version':COLLECTOR_VERSION,'workspace':str(work),'instruction_files':{str(p):hashlib.sha256(p.read_bytes()).hexdigest() for p in instructions if p.is_file()},'started_at_unix':time.time(),'cli_version':subprocess.run(['codex','--version'],capture_output=True,text=True).stdout.strip(),'prompt':prompt,'prompt_sha256':hashlib.sha256(prompt.encode()).hexdigest(),'command':cmd,'task_type':TASKS[task][1],'scope':TASKS[task][2],'validator_sha256':hashlib.sha256(pathlib.Path(CUSTOM[task]['validator']).read_bytes()).hexdigest() if task in CUSTOM else hashlib.sha256(VALIDATOR_VERSION.encode()).hexdigest(),'quota_attribution':'unavailable; sibling activity unmeasured','clock':'monotonic_ns','timeout':timeout}
 (dest/'context.json').write_text(json.dumps(context,indent=2))
 db.execute('INSERT INTO runs VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?)',(rid,campaign,model,effort,task,repeat,'running',None,0,None,0,'{}',str(dest),json.dumps(context))); db.commit()
 (dest/'quota-before.json').write_text(json.dumps(quota_snapshot(),indent=2))
 start=time.monotonic(); first=None; actions=0; tokens={}; status='failed'; failed=False
 with (dest/'stderr.txt').open('w') as err, (dest/'events.jsonl').open('w') as raw:
  p=subprocess.Popen(cmd,stdout=subprocess.PIPE,stderr=err,start_new_session=True)
  (dest/'process.json').write_text(json.dumps({'pid':p.pid,'started_at_unix':time.time(),'ownership':'spawned by this runner; no shared process-group signaling'}))
  cleanup=None
  sel=selectors.DefaultSelector(); sel.register(p.stdout,selectors.EVENT_READ); pending=b''
  def record(line):
   nonlocal first,actions,tokens,status,failed
   elapsed=time.monotonic()-start
   try:
    e=json.loads(line)
    if not isinstance(e,dict):raise ValueError('non-object event')
   except ValueError:e={'type':'unparsed','raw':line.decode(errors='replace')}
   raw.write(json.dumps({'elapsed_s':elapsed,'event':e})+'\n');raw.flush()
   if first is None:first=elapsed
   if e.get('type')=='item.completed' and (e.get('item') or {}).get('type') in ACTION_TYPES:actions+=1
   if e.get('type')=='item.completed' and (e.get('item') or {}).get('type') in ('command_execution','file_change'):
    try:capture_snapshot(work,dest,elapsed)
    except OSError as error:
     with (dest/'snapshot-errors.jsonl').open('a') as f:f.write(json.dumps({'elapsed_s':elapsed,'error':str(error)})+'\n')
   if e.get('type')=='turn.completed':tokens=e.get('usage') or {};status='completed'
   if e.get('type')=='turn.failed':failed=True
  while sel.get_map():
   if time.monotonic()-start>timeout:
    status='timeout';preserve_workspace(work,dest);cleanup=stop_child(p);break
   for key,_ in sel.select(.2):
    chunk=os.read(key.fd,65536)
    if not chunk:sel.unregister(key.fileobj); continue
    pending+=chunk
    while b'\n' in pending:
     line,pending=pending.split(b'\n',1);record(line)
  if pending:record(pending)
  try:rc=cleanup['returncode'] if cleanup is not None else p.wait(timeout=max(.01,timeout-(time.monotonic()-start)))
  except subprocess.TimeoutExpired:
   status='timeout';preserve_workspace(work,dest);cleanup=stop_child(p);rc=cleanup['returncode']
  if cleanup is not None:(dest/'cleanup.json').write_text(json.dumps(cleanup,indent=2))
  sel.close();p.stdout.close()
 seconds=time.monotonic()-start
 (dest/'quota-after.json').write_text(json.dumps(quota_snapshot(),indent=2))
 if status!='timeout' and (rc or failed):status='failed'
 passed,details=validate(task,work) if status=='completed' else (False,{'reason':status})
 (dest/'validation.json').write_text(json.dumps(details,indent=2))
 (dest/'artifact-hashes.json').write_text(json.dumps({str(p.relative_to(work)):hashlib.sha256(p.read_bytes()).hexdigest() for p in work.rglob('*') if p.is_file() and not p.is_symlink() and '__pycache__' not in p.parts},indent=2))
 preserve_workspace(work,dest)
 if p.poll() is not None:shutil.rmtree(work)
 else:(dest/'retained-workspace.json').write_text(json.dumps({'path':str(work),'pid':p.pid,'reason':'CLI was not reaped; preserve live workspace'}))
 db.execute('UPDATE runs SET status=?,seconds=?,actions=?,first_event=?,passed=?,tokens=? WHERE id=?',(status,seconds,actions,first,int(passed),json.dumps(tokens),rid));db.commit()
 print(json.dumps(dict(id=rid,model=model,effort=effort,task=task,status=status,seconds=round(seconds,2),passed=passed)),flush=True)
 return rid

def reconcile(db):
 """Replay raw evidence after a collector version change, preserving source files."""
 for rid,artifact in db.execute("SELECT id,artifact FROM runs WHERE status != 'running'").fetchall():
  path=pathlib.Path(artifact);seen=set();usage={};starts={};durations=[];last=None;gap=None;counts=collections.Counter();errors=[]
  for number,line in enumerate((path/'events.jsonl').read_text().splitlines(),1):
   envelope=json.loads(line);event=envelope.get('event',{});elapsed=envelope.get('elapsed_s',0);item=event.get('item') or {};kind=item.get('type');key=(kind,item.get('id',number))
   if last is not None and (gap is None or elapsed-last[0]>gap['seconds']):gap={'seconds':elapsed-last[0],'previous_line':last[1],'next_line':number}
   last=(elapsed,number)
   if event.get('type') in ('error','turn.failed'):errors.append({'line':number,'event':event})
   if event.get('type')=='item.started':starts[key]=elapsed
   if event.get('type')=='item.completed' and kind in ACTION_TYPES and key not in seen:
    seen.add(key);counts[kind]+=1
    if key in starts:durations.append({'type':kind,'id':key[1],'observed_delivery_seconds':elapsed-starts[key],'end_line':number})
   if event.get('type')=='turn.completed':usage=event.get('usage') or {}
  summary={'schema':1,'action_definition':sorted(ACTION_TYPES),'actions':dict(counts),'transport_errors':errors,'longest_event_gap':gap,'action_durations':durations}
  (path/'behavior.json').write_text(json.dumps(summary,indent=2))
  db.execute('UPDATE runs SET actions=?,tokens=? WHERE id=?',(len(seen),json.dumps(usage),rid))
 db.commit()

def plot_anchor(rows, base):
 groups=collections.defaultdict(list)
 for r in rows:
  if r[2]=='anchor' and r[3]=='completed' and r[6]:groups[r[0],r[1]].append(r)
 ordered=sorted(groups,key=lambda k:(k[0],{'low':0,'medium':1,'high':2}.get(k[1],3)))
 width=1050;height=100+len(ordered)*40
 svg=[f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" role="img"><title>Anchor task completion times</title><rect width="100%" height="100%" fill="#14171c"/><g font-family="monospace" font-size="14" fill="#edf0f5"><text x="20" y="28">Anchor task, accepted runs — exploratory workflow pilot; dots = runs; line = range</text>']
 maximum=max([r[4] for rs in groups.values() for r in rs]+[1]);scale=620/maximum
 for tick in range(6):
  x=330+tick*124;value=maximum*tick/5
  svg.append(f'<path d="M{x} 48V{height-30}" stroke="#303744"/><text x="{x}" y="{height-8}">{value:.1f}s</text>')
 for i,k in enumerate(ordered):
  rs=groups[k];ts=[r[4] for r in rs];y=70+i*40;lo=330+min(ts)*scale;hi=330+max(ts)*scale
  svg.append(f'<text x="20" y="{y+5}">{html.escape(k[0])} / {html.escape(k[1])}</text><path d="M{lo:.1f} {y}H{hi:.1f}" stroke="#73c49b" stroke-width="3"/>')
  for r in rs:
   svg.append(f'<circle cx="{330+r[4]*scale:.1f}" cy="{y}" r="5" fill="#73c49b"><title>{r[4]:.3f}s, {r[5]} actions</title></circle>')
 svg.append('</g></svg>');(base/'anchor.svg').write_text(''.join(svg))

def report(db, base):
 rows=db.execute("SELECT model,effort,task,status,seconds,actions,passed,tokens FROM runs WHERE status != 'running' ORDER BY rowid").fetchall()
 groups=collections.defaultdict(list)
 for r in rows:groups[r[0],r[1]].append(r)
 lines=['# Model transmission pilot','', 'Exploratory workflow data: the initial pilot inherited local project instructions and ran during harness development. Inspect Cargo/build and provider-retry overhead before comparing models. This dataset does not establish intrinsic model speed.', '', 'Quota fuel: unavailable until attributable five-hour samples exist. Tokens are recorded separately, never converted to quota. Action rate counts completed command/tool/file-change items; it is not a quality score. n≤3 is descriptive only.','', '| Model / effort | n | pass | median s | range s | actions/s |','|---|---:|---:|---:|---:|---:|']
 svg=['<svg xmlns="http://www.w3.org/2000/svg" width="1000" height="'+str(90+len(groups)*34)+'"><rect width="100%" height="100%" fill="#14171c"/><g fill="#edf0f5" font-family="monospace" font-size="14"><text x="20" y="28">Completion time (all attempts); green = all correct; orange = failures present</text>']
 scale=600/max([r[4] or 0 for r in rows]+[1])
 for i,((m,e),rs) in enumerate(groups.items()):
  times=[r[4] for r in rs if r[4] is not None]; med=statistics.median(times) if times else 0; total=sum(times)
  lines.append(f'| {m} / {e} | {len(rs)} | {sum(r[6] for r in rs)}/{len(rs)} | {med:.2f} | {min(times,default=0):.2f}–{max(times,default=0):.2f} | {sum(r[5] for r in rs)/total if total else 0:.3f} |')
  y=60+i*34; color='#73c49b' if all(r[6] for r in rs) else '#e5ad64'
  svg.append(f'<text x="20" y="{y}">{html.escape(m)} {html.escape(e)}</text><rect x="310" y="{y-14}" width="{med*scale:.1f}" height="18" fill="{color}"/><text x="{320+med*scale:.1f}" y="{y}">{med:.1f}s</text>')
  for r in rs:
   if r[4] is not None:svg.append(f'<circle cx="{310+r[4]*scale:.1f}" cy="{y-5}" r="3" fill="#ffffff"/>')
 lines += ['', '## Correctness-gated task comparisons', '', '| Task | Model / effort | accepted / attempts | median accepted s | range accepted s |', '|---|---|---:|---:|---:|']
 strata=collections.defaultdict(list)
 for r in rows:strata[r[2],r[0],r[1]].append(r)
 for (task,m,e),rs in sorted(strata.items()):
  ts=[r[4] for r in rs if r[6] and r[3]=='completed']
  med=f'{statistics.median(ts):.2f}' if ts else '—'
  span=f'{min(ts):.2f}–{max(ts):.2f}' if ts else '—'
  lines.append(f'| {task} | {m} / {e} | {len(ts)}/{len(rs)} | {med} | {span} |')
 lines += ['', '## Quota observations', '', '| Run | shared 5h delta (percentage points) | shared points/minute | attribution |', '|---|---:|---:|---|']
 for rid,artifact,seconds in db.execute("SELECT id,artifact,seconds FROM runs WHERE status != 'running' AND artifact IS NOT NULL"):
  path=pathlib.Path(artifact)
  try:
   before=json.loads((path/'quota-before.json').read_text())['limits']['primary']
   after=json.loads((path/'quota-after.json').read_text())['limits']['primary']
   delta=after['usedPercent']-before['usedPercent']
   if before['windowDurationMins']!=300 or after['windowDurationMins']!=300 or before['resetsAt']!=after['resetsAt'] or delta<0:raise ValueError('window changed')
   sampling=json.loads((path/'quota-before.json').read_text()).get('sampling','boundary RPC')
   lines.append(f'| {rid[:8]} | {delta:.2f} | {delta*60/seconds:.3f} | shared, siblings unmeasured; {sampling} |')
  except (OSError,KeyError,ValueError,TypeError,ZeroDivisionError):pass
 lines += ['', '## Token accounting', '', '| Model / effort | input tokens | cached input tokens | output tokens |', '|---|---:|---:|---:|']
 for (m,e),rs in groups.items():
  usage=[json.loads(r[7] or '{}') for r in rs]
  lines.append(f"| {m} / {e} | {sum(u.get('input_tokens',0) for u in usage)} | {sum(u.get('cached_input_tokens',0) for u in usage)} | {sum(u.get('output_tokens',0) for u in usage)} |")
 lines += ['', '## Behavior inspection' , '', 'Largest completion times first; event files retain surrounding context.', '']
 for rid,m,e,task,seconds,artifact in db.execute("SELECT id,model,effort,task,seconds,artifact FROM runs WHERE status != 'running' ORDER BY seconds DESC LIMIT 8"):
  lines.append(f'- {m}/{e}, {task}, {seconds:.2f}s: [{rid[:8]} events]({artifact}/events.jsonl), [validation]({artifact}/validation.json)')
 svg.append('</g></svg>'); (base/'report.svg').write_text(''.join(svg)); (base/'report.md').write_text('\n'.join(lines)+'\n')
 plot_anchor(rows,base)
 print(base/'report.md')

def select_gear(db, task, minimum):
 signatures=set()
 for (context,) in db.execute("SELECT context FROM runs WHERE task=? AND status != 'running'",(task,)):
  c=json.loads(context or '{}');signatures.add((c.get('prompt_sha256'),c.get('validator_sha256','legacy pilot'),c.get('schema'),c.get('collector_version'),c.get('cli_version'),tuple(sorted(c.get('instruction_files',{}).values()))))
 if len(signatures)>1:return {'selected':None,'error':'incompatible task definitions or validator versions; use an isolated dataset','task':task}
 groups=collections.defaultdict(list)
 for model,effort,status,passed,seconds in db.execute("SELECT model,effort,status,passed,seconds FROM runs WHERE task=? AND status != 'running'",(task,)):
  groups[model,effort].append((status,passed,seconds))
 candidates=[]
 for (model,effort),rs in groups.items():
  if len(rs)<minimum or not all(status=='completed' and passed for status,passed,_ in rs):continue
  ts=[s for _,_,s in rs]
  candidates.append({'model':model,'effort':effort,'n':len(rs),'median_seconds':statistics.median(ts),'range_seconds':[min(ts),max(ts)]})
 candidates.sort(key=lambda c:c['median_seconds'])
 return {'task':task,'objective':'observed accepted completion latency','provisional':True,'minimum_samples':minimum,'selected':candidates[0] if candidates else None,'candidates':candidates,'fuel_optimized':False,'limitation':'Small observational sample; task-specific candidate only. Validate independently before automatic switching.'}

def main():
 ap=argparse.ArgumentParser();ap.add_argument('command',choices=['run','report','plan','select','reconcile','explore']);ap.add_argument('--data',type=pathlib.Path,default=ROOT/'data');ap.add_argument('--efforts',nargs='+',default=['low','medium','high']);ap.add_argument('--models',nargs='+',default=MODELS);ap.add_argument('--timeout',type=int,default=180);ap.add_argument('--seed',type=int,default=42);ap.add_argument('--campaign',default=None);ap.add_argument('--suite',type=pathlib.Path);ap.add_argument('--task',default='anchor');ap.add_argument('--min-samples',type=int,default=2);ap.add_argument('--protocol',type=pathlib.Path)
 args=ap.parse_args()
 if args.command=='explore':
  if not args.protocol or not args.protocol.is_file():ap.error('explore requires --protocol pointing to a trusted local Python protocol')
  import sys
  raise SystemExit(subprocess.call([sys.executable,str(args.protocol.resolve())]))
 if len(set(args.models))!=len(args.models) or len(set(args.efforts))!=len(args.efforts):ap.error('duplicate models or efforts would exceed three runs per pair')
 if args.min_samples<2:ap.error('selection requires at least two observations')
 if args.timeout<=0:ap.error('timeout must be positive')
 if args.campaign and (not args.campaign.replace('-','').replace('_','').isalnum()):ap.error('campaign must use letters, digits, hyphens or underscores')
 if args.suite:
  suite=json.loads(args.suite.read_text())
  if 'anchor' not in suite or len(suite)<2:ap.error('suite requires anchor and at least one rotating task')
  TASKS.clear()
  for name,entry in suite.items():
   validator=(args.suite.resolve().parent/entry['validator']).resolve()
   if not validator.is_file():ap.error('missing validator: '+str(validator))
   CUSTOM[name]={**entry,'validator':str(validator)}
   TASKS[name]=(entry['prompt'],entry['family'],entry['scope'])
 base=args.data.resolve(); campaign=args.campaign or str(uuid.uuid4())
 rotating=[t for t in TASKS if t!='anchor']
 plan=[(m,e,t,i) for mi,m in enumerate(args.models) for ei,e in enumerate(args.efforts) for i,t in enumerate(['anchor','anchor',rotating[(mi+ei)%len(rotating)]])]
 random.Random(args.seed).shuffle(plan)
 if args.command=='plan':print(json.dumps({'campaign':campaign,'seed':args.seed,'runs':plan},indent=2));return
 db=connect(base/'runs.sqlite3')
 if args.command=='reconcile':reconcile(db)
 if args.command=='select':
  print(json.dumps(select_gear(db,args.task,args.min_samples),indent=2));db.close();return
 if args.command=='run':
  # Lock across campaigns: parallel siblings would confound shared quota attribution.
  import fcntl
  with (base/'runner.lock').open('w') as lock:
   fcntl.flock(lock,fcntl.LOCK_EX|fcntl.LOCK_NB)
   plan_path=base/(campaign+'.plan.json')
   planned={'seed':args.seed,'runs':[list(x) for x in plan]}
   if plan_path.exists() and json.loads(plan_path.read_text())!=planned:ap.error('campaign already exists with a different plan; choose a new campaign')
   plan_path.write_text(json.dumps(planned,indent=2))
   for model,effort,task,repeat in plan:
    if db.execute('SELECT 1 FROM runs WHERE campaign=? AND model=? AND effort=? AND repeat=?',(campaign,model,effort,repeat)).fetchone():continue
    run_one(db,base,campaign,model,effort,task,repeat,args.timeout)
 report(db,base)
 db.close()
if __name__=='__main__':main()
