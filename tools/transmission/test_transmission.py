import pathlib, tempfile, unittest
import transmission as t
class ProtocolTests(unittest.TestCase):
 def test_oracles_reject_bad_solutions(self):
  with tempfile.TemporaryDirectory() as d:
   p=pathlib.Path(d);(p/'solution.py').write_text('def solve(x): return []')
   for task in t.TASKS:self.assertFalse(t.validate(task,p)[0])
 def test_correct_anchor_and_mutation(self):
  with tempfile.TemporaryDirectory() as d:
   p=pathlib.Path(d);(p/'solution.py').write_text("def solve(es):\n d={e['id']:e for e in es}\n return [e['id'] for e in sorted(d.values(),key=lambda e:(e['timestamp'],e['id'])) if e['value']>=0]\n")
   self.assertTrue(t.validate('anchor',p)[0])
   (p/'solution.py').write_text('def solve(es):\n es.clear()\n return []\n')
   self.assertFalse(t.validate('anchor',p)[0])
 def test_report_empty(self):
  with tempfile.TemporaryDirectory() as d:
   p=pathlib.Path(d);db=t.connect(p/'runs.sqlite3');self.addCleanup(db.close);t.report(db,p)
   self.assertTrue((p/'report.svg').exists())

class RunnerTests(unittest.TestCase):
 def test_fake_transport_records_and_validates(self):
  import os,unittest.mock
  with tempfile.TemporaryDirectory() as d:
   p=pathlib.Path(d);binpath=p/'bin';binpath.mkdir()
   fake=binpath/'codex'
   fake.write_text('''#!/usr/bin/env python3
import json,sys,pathlib
if '--version' in sys.argv:print('fixture');sys.exit()
if 'app-server' in sys.argv:
 for line in sys.stdin:
  msg=json.loads(line)
  if msg.get('id')==1:print(json.dumps({'id':1,'result':{}}),flush=True)
  if msg.get('id')==2:print(json.dumps({'id':2,'result':{'rateLimits':{'primary':{'usedPercent':5,'windowDurationMins':300,'resetsAt':123}}}}),flush=True)
 sys.exit()
work=pathlib.Path(sys.argv[sys.argv.index('-C')+1])
(work/'solution.py').write_text("def solve(es):\\n d={e['id']:e for e in es}\\n return [e['id'] for e in sorted(d.values(),key=lambda e:(e['timestamp'],e['id'])) if e['value']>=0]\\n")
print('malformed record',flush=True)
print(json.dumps({'type':'error','message':'Reconnecting...'}),flush=True)
for event in [{'type':'item.completed','item':{'type':'command_execution'}},{'type':'turn.completed','usage':{'input_tokens':5,'output_tokens':8}}]:print(json.dumps(event),flush=True)
''')
   fake.chmod(0o755)
   db=t.connect(p/'runs.sqlite3');self.addCleanup(db.close)
   with unittest.mock.patch.dict(os.environ,{'PATH':str(binpath)+os.pathsep+os.environ['PATH']}):
    t.run_one(db,p,'fixture','fake','low','anchor',0,10)
   row=db.execute('select status,actions,passed,tokens from runs').fetchone()
   self.assertEqual(row[:3],('completed',1,1));self.assertEqual(__import__('json').loads(row[3])['output_tokens'],8)
   with unittest.mock.patch.object(t,'quota_snapshot',return_value={'error':'fixture missing quota'}), unittest.mock.patch.dict(os.environ,{'PATH':str(binpath)+os.pathsep+os.environ['PATH']}):
    fake.write_text("#!/usr/bin/env python3\nimport sys,time\nif '--version' in sys.argv: print('fixture');sys.exit()\ntime.sleep(10)\n")
    t.run_one(db,p,'fixture','fake','low','anchor',1,.15)
    self.assertEqual(db.execute("select status,passed from runs where repeat=1").fetchone(),('timeout',0))
    fake.write_text("#!/usr/bin/env python3\nimport sys,json\nif '--version' in sys.argv: print('fixture');sys.exit()\nprint(json.dumps({'type':'turn.failed','message':'unsupported model'}))\nprint(json.dumps({'type':'turn.completed'}))\n")
    t.run_one(db,p,'fixture','fake','low','anchor',2,5)
    self.assertEqual(db.execute("select status,passed from runs where repeat=2").fetchone(),('failed',0))
   t.report(db,p)
   import xml.etree.ElementTree as ET
   ET.parse(p/'report.svg')
 def test_running_excluded_from_report(self):
  with tempfile.TemporaryDirectory() as d:
   p=pathlib.Path(d);db=t.connect(p/'runs.sqlite3');self.addCleanup(db.close)
   db.execute('insert into runs(id,model,effort,task,status) values(?,?,?,?,?)',('x','unfinished','low','anchor','running'));db.commit()
   t.report(db,p);self.assertNotIn('unfinished', (p/'report.md').read_text())

class SelectionTests(unittest.TestCase):
 def test_selection_requires_repeats_and_acceptance(self):
  with tempfile.TemporaryDirectory() as d:
   db=t.connect(pathlib.Path(d)/'runs.sqlite3');self.addCleanup(db.close)
   for i,(model,passed,seconds) in enumerate([('fast-failing',0,1),('fast-failing',1,1),('once',1,2),('valid',1,4),('valid',1,6)]):
    db.execute('insert into runs(id,model,effort,task,status,passed,seconds,context) values(?,?,?,?,?,?,?,?)',(str(i),model,'low','anchor','completed',passed,seconds,'{}'))
   db.commit();choice=t.select_gear(db,'anchor',2)
   self.assertEqual(choice['selected']['model'],'valid');self.assertEqual(choice['selected']['median_seconds'],5)
   db.execute('update runs set context=? where id=?',('{"prompt_sha256":"different"}','4'));db.commit()
   self.assertIsNone(t.select_gear(db,'anchor',2)['selected'])
 def test_replay_deduplicates_action_ids(self):
  import json
  with tempfile.TemporaryDirectory() as d:
   p=pathlib.Path(d);db=t.connect(p/'runs.sqlite3');self.addCleanup(db.close)
   events=[{'elapsed_s':i,'event':{'type':typ,'item':{'type':'file_change','id':'same'}}} for i,typ in enumerate(['item.started','item.completed','item.completed'])]
   (p/'events.jsonl').write_text('\n'.join(json.dumps(e) for e in events))
   db.execute('insert into runs(id,status,artifact) values(?,?,?)',('fixture','completed',str(p)));db.commit();t.reconcile(db)
   self.assertEqual(db.execute('select actions from runs').fetchone()[0],1)
   self.assertEqual(json.loads((p/'behavior.json').read_text())['action_durations'][0]['observed_delivery_seconds'],1)

class TrajectoryTests(unittest.TestCase):
 def test_seed_preserved_without_grader_leak(self):
  import os,json,unittest.mock
  with tempfile.TemporaryDirectory() as d:
   p=pathlib.Path(d);seed=p/'seed';seed.mkdir();(seed/'retained.txt').write_text('old code');(seed/'_grader').mkdir();(seed/'_grader/hidden.log').write_text('hidden')
   grader=p/'check.py';grader.write_text("import sys,pathlib; p=pathlib.Path(sys.argv[1]); assert (p/'retained.txt').read_text()=='old code'; assert not (p/'_grader').exists()")
   binary=p/'codex';binary.write_text("#!/usr/bin/env python3\nimport sys,json\nprint('fixture' if '--version' in sys.argv else json.dumps({'type':'turn.completed'}))\n");binary.chmod(0o755)
   data=p/'data';db=t.connect(data/'runs.sqlite3');self.addCleanup(db.close)
   with unittest.mock.patch.dict(t.CUSTOM,{'anchor':{'validator':str(grader),'seed_workspace':str(seed)}}),unittest.mock.patch.object(t,'quota_snapshot',return_value={}),unittest.mock.patch.dict(os.environ,{'PATH':str(p)+os.pathsep+os.environ['PATH']}):
    rid=t.run_one(db,data,'fixture','fake','medium','anchor',0,5)
   passed,context=db.execute('select passed,context from runs where id=?',(rid,)).fetchone();self.assertEqual(passed,1);self.assertIn('retained.txt',json.loads(context)['seed_hashes']);self.assertNotIn('_grader/hidden.log',json.loads(context)['seed_hashes'])

class SnapshotTests(unittest.TestCase):
 def test_snapshots_restore_versions_without_grader_files(self):
  import json
  with tempfile.TemporaryDirectory() as d:
   p=pathlib.Path(d);work=p/'work';work.mkdir();dest=p/'run';dest.mkdir();(work/'app.py').write_text('v1');(work/'_grader').mkdir();(work/'_grader/hidden').write_text('test feedback')
   first=t.capture_snapshot(work,dest,1);(work/'app.py').write_text('v2');second=t.capture_snapshot(work,dest,2)
   self.assertEqual((p/'blobs'/first['files']['app.py']).read_text(),'v1');self.assertEqual((p/'blobs'/second['files']['app.py']).read_text(),'v2');self.assertNotIn('_grader/hidden',second['files']);self.assertEqual(len((dest/'snapshots.jsonl').read_text().splitlines()),2)
 def test_snapshot_caps_and_external_symlinks(self):
  with tempfile.TemporaryDirectory() as d:
   p=pathlib.Path(d);work=p/'work';work.mkdir();dest=p/'run';dest.mkdir();(work/'large').write_bytes(b'a'*1048577);(work/'link').symlink_to(p/'outside');(p/'outside').write_text('outside')
   snap=t.capture_snapshot(work,dest,1);self.assertFalse(snap['files']);self.assertEqual(set(snap['skipped']),{'large','link'})

class CleanupTests(unittest.TestCase):
 def test_permission_denial_does_not_abort_recovery(self):
  import subprocess
  class Denied:
   returncode=None
   def poll(self):return None
   def terminate(self):raise PermissionError('fixture denied')
   def kill(self):raise PermissionError('fixture denied')
   def wait(self,timeout):raise subprocess.TimeoutExpired('fixture',timeout)
  result=t.stop_child(Denied());self.assertFalse(result['reaped']);self.assertEqual(len(result['errors']),2)
 def test_owned_process_can_be_reaped(self):
  import subprocess,sys
  p=subprocess.Popen([sys.executable,'-c','import time;time.sleep(20)'])
  result=t.stop_child(p);self.assertTrue(result['reaped']);self.assertIsNotNone(p.poll())

if __name__=='__main__':unittest.main()
