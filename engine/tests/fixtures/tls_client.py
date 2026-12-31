"""Run a native client against a TLS-only server with temporary client and server identities."""
import json
import os
import subprocess
import sys
import tempfile
import socket
import ssl
import time
from pathlib import Path
def run(args,**kw): return subprocess.run(args,capture_output=True,check=True,timeout=12,**kw)
exe=Path(sys.argv[1]).resolve(strict=True)
with tempfile.TemporaryDirectory() as d:
 d=Path(d)
 run(['openssl','req','-x509','-newkey','rsa:2048','-nodes','-days','1','-subj','/CN=testCA','-addext','basicConstraints=critical,CA:TRUE','-addext','keyUsage=critical,keyCertSign,cRLSign','-addext','subjectKeyIdentifier=hash','-out','ca.crt','-keyout','ca.key'],cwd=d)
 for role,usage in [('server','serverAuth'),('client','clientAuth'),('replacement','serverAuth')]:
  run(['openssl','req','-newkey','rsa:2048','-nodes','-subj','/CN='+role,'-out',role+'.csr','-keyout',role+'.key'],cwd=d)
  (d/'ext').write_text('basicConstraints=CA:FALSE\nauthorityKeyIdentifier=keyid:always\nsubjectAltName=DNS:localhost\nextendedKeyUsage='+usage+'\n')
  run(['openssl','x509','-req','-in',role+'.csr','-CA','ca.crt','-CAkey','ca.key','-CAcreateserial','-out',role+'.crt','-days','1','-extfile','ext'],cwd=d)
 def env(role):
  return {**os.environ,'KX_SSL_CERT_FILE':str(d/(role+'.crt')),'KX_SSL_KEY_FILE':str(d/(role+'.key')),'KX_SSL_CA_CERT_FILE':str(d/'ca.crt')}
 with subprocess.Popen([exe,'-E','2','-p','0'],env={**env('server'),'KX_SSL_VERIFY_CLIENT':'YES'},stderr=subprocess.PIPE, text=True) as db:
  try:
   port=int(db.stderr.readline().strip().rsplit(':',1)[1])
   def invoke(host,environ):
    return subprocess.run([exe,'-e',f'h:hopen (":tcps://{host}:{port}";2000);h"6*7"'],env=environ,capture_output=True,text=True,timeout=8)
   ok=invoke('localhost',env('client'));assert (ok.returncode,ok.stdout)==(0,'42\n'),ok
   def connection_status(query):
    source=f'h:hopen (":tcps://localhost:{port}";2000);'+query
    return run([exe,'-e',source],env=env('client'),text=True).stdout.strip()
   assert connection_status('count .z.e') == '0'
   assert connection_status('s:h".z.e";s[`CERT;`SUBJECT]') == '"/CN=client"'
   assert connection_status('s:h".z.e";s[`CERT;`ISSUER]') == '"/CN=testCA"'
   assert connection_status('s:h".z.e";s[`CERT;`VERIFIED]') == '1b'
   assert connection_status('s:h".z.e";s[`CERT;`VERIFYERROR]') == '0'
   assert connection_status('s:h".z.e";s[`PROTOCOL]') == '`TLSv1.3'
   assert connection_status('s:h".z.e";string s[`CIPHER]').startswith('"TLS_')
   serial=run(['openssl','x509','-in',str(d/'client.crt'),'-noout','-serial'],text=True).stdout.strip().split('=')[1]
   assert connection_status('s:h".z.e";s[`CERT;`SERIALNUMBER]') == '"'+serial.lstrip('0')+'"'
   assert connection_status(r's:h".z.w\".z.e\"";s[`CERT;`SUBJECT]') == '"/CN=server"'
   wrong=invoke('127.0.0.1',env('client'));assert wrong.returncode!=0,wrong
   no_cert={k:v for k,v in env('client').items() if k not in ('KX_SSL_CERT_FILE','KX_SSL_KEY_FILE')}
   denied=invoke('localhost',no_cert);assert denied.returncode!=0,denied
   ctx=ssl.create_default_context(cafile=d/"ca.crt")
   ctx.load_cert_chain(d/"client.crt",d/"client.key")
   def peer_cert():
    with socket.create_connection(("127.0.0.1",port),timeout=2) as raw:
     with ctx.wrap_socket(raw,server_hostname="localhost") as channel:
      return channel.getpeercert(binary_form=True)
   # The same verified transport also serves HTTP and WebSocket traffic.
   def web():
    raw=socket.create_connection(("127.0.0.1",port),timeout=4)
    return ctx.wrap_socket(raw,server_hostname="localhost",suppress_ragged_eofs=False)
   with web() as channel:
    channel.sendall(b"GET /?6%2A7 HTTP/1.1\r\nHost: localhost\r\n\r\n")
    with channel.makefile("rb") as stream:
     response=stream.read()
     assert response.startswith(b"HTTP/1.1 200 OK") and b"<pre>42\n" in response, response
   hooks=r'.z.ph:{[m]"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n",first first m};.z.ws:{got::x};1'
   assert connection_status('h'+json.dumps(hooks))=="1"
   with web() as channel:
    channel.sendall(b"GET /a HTTP/1.1\r\nHost: localhost\r\n\r\n"
                    b"GET /b HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
    with channel.makefile("rb") as stream:
     header=b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n"
     assert stream.read()==header+b"a"+header+b"b"
   with web() as channel:
    channel.sendall(b"GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\n"
                    b"Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n"
                    b"Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n")
    with channel.makefile("rb") as stream:
     assert stream.readline().startswith(b"HTTP/1.1 101")
     while True:
      field=stream.readline()
      assert field
      if field==b"\r\n": break
     channel.sendall(b"\x01\x81abcd\x00\x80\x81abcd\x03") # masked "a" then "b"
     channel.sendall(b"\x89\x81abcd"+bytes([ord("a")^42]))
     assert stream.read(3)==b"\x8a\x01*"
     channel.sendall(b"\x88\x80abcd")
     assert stream.read(2)==b"\x88\x00"
   assert connection_status('h"got"')=='"ab"'
   before=peer_cert()
   os.replace(d/"replacement.crt",d/"server.crt")
   time.sleep(1.3)
   assert peer_cert()==before,"half-rotated key pair displaced working certificate"
   os.replace(d/"replacement.key",d/"server.key")
   expected=ssl.PEM_cert_to_DER_cert((d/"server.crt").read_text())
   deadline=time.monotonic()+6
   while peer_cert()!=expected:
    assert time.monotonic()<deadline,"server did not switch certificates"
    time.sleep(0.1)
   assert invoke("localhost",env("client")).stdout=="42\n"
   print('Native mutually authenticated IPC returned 42. A mismatched hostname and a missing client certificate both failed.')
  finally:db.terminate();db.wait()

 import http.server
 import threading
 class Hello(http.server.BaseHTTPRequestHandler):
  def do_GET(self):
   body=b"hello"
   self.send_response(200)
   if self.path!="/until-close":
    self.send_header("Content-Length",str(len(body)))
   self.end_headers()
   self.wfile.write(body[:-1] if self.path=="/truncated" else body)
   if self.path=="/until-close":
    # A close-delimited HTTPS response needs an authenticated end of stream.
    self.wfile.flush()
    self.connection.settimeout(2)
    try: self.connection.unwrap().close()
    except (ssl.SSLEOFError,ConnectionResetError,BrokenPipeError,TimeoutError):
     # Clients can close after receiving the server's close_notify.
     pass
  def log_message(self, *args): pass
 with http.server.ThreadingHTTPServer(("127.0.0.1",0),Hello) as httpd:
  ctx=ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
  ctx.load_cert_chain(d/"server.crt",d/"server.key")
  httpd.socket=ctx.wrap_socket(httpd.socket,server_side=True)
  thread=threading.Thread(target=httpd.serve_forever)
  thread.start()
  try:
   client_env={**os.environ,"KX_SSL_CA_CERT_FILE":str(d/"ca.crt"),"no_proxy":"*"}
   for name,path,expected in [
    ("localhost","/",True),
    ("localhost","/until-close",True),
    ("localhost","/truncated",False),
    ("127.0.0.1","/",False),
   ]:
    url=f":https://{name}:{httpd.server_port}{path}"
    result=subprocess.run([exe,"-e",f'.Q.hg "{url}"'],env=client_env,capture_output=True,timeout=8)
    assert (result.returncode==0)==expected,(url,result.stderr)
    if expected: assert result.stdout==b'"hello"\n',result.stdout
    else: assert not result.stdout,(url,result.stdout)
  finally: httpd.shutdown();thread.join()
