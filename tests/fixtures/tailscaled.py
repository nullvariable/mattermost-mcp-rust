#!/usr/bin/python3
import json, os, signal, socket, sys, threading
from pathlib import Path
args = sys.argv[1:]
state = Path(next(a[11:] for a in args if a.startswith('--statedir=')))
(state / 'daemon.json').write_text(json.dumps({'args':args,'env':dict(os.environ),'pid':os.getpid()}))
# State creation before readiness must not defeat the fresh-state exception.
(state / 'tailscaled.state').touch()
path = next(a[9:] for a in args if a.startswith('--socket='))
try: os.unlink(path)
except FileNotFoundError: pass
s = socket.socket(socket.AF_UNIX)
s.bind(path)
s.listen()
def stop(*_):
    (state / 'terminated').touch()
    s.close()
    sys.exit(0)
signal.signal(signal.SIGTERM, stop)
def answer(c):
    with c:
        data = b''
        while b'\r\n\r\n' not in data:
            part = c.recv(4096)
            if not part: return
            data += part
        body = b'{"BackendState":"Running"}'
        if b'/whois?' in data:
            body = b'{"Node":{"StableID":"node-fixture","Hostinfo":{"Hostname":"fixture-device"},"Tags":[]}}' 
        c.sendall(b'HTTP/1.1 200 OK\r\nContent-Length: '+str(len(body)).encode()+b'\r\nConnection: close\r\n\r\n'+body)
while True:
    c, _ = s.accept()
    threading.Thread(target=answer,args=(c,),daemon=True).start()
