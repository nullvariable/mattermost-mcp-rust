#!/usr/bin/python3
import json, os, stat, sys, time
from pathlib import Path
args = sys.argv[1:]
state = Path(next(a[9:] for a in args if a.startswith('--socket='))).parent
with (state / 'commands.jsonl').open('a') as f: f.write(json.dumps(args)+'\n')
if args[1] == 'up':
    key = Path(next(a[16:] for a in args if a.startswith('--auth-key=file:')))
    assert key.read_text() == 'tskey-auth-PLACEHOLDER'
    assert stat.S_IMODE(key.stat().st_mode) == 0o600
    assert stat.S_IMODE(key.parent.stat().st_mode) == 0o700
    (state / 'key-path').write_text(str(key))
if (state / 'hang-cli').exists():
    (state / 'cli-pid').write_text(str(os.getpid()))
    time.sleep(120)
if (state / 'fail-all').exists() or (args[1:3] == ['serve','reset'] and (state / 'fail-reset').exists()) or (args[1:3] == ['serve','--bg'] and (state / 'fail-serve').exists()):
    print('suppressed tskey-auth-PLACEHOLDER',file=sys.stderr)
    sys.exit(1)
