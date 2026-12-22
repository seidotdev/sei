"""A Git host on this machine: Git's own server, behind a login and a list of what was asked.
Arguments: the folder of repositories, the credential it takes, and a folder for its files. There,
`port` has where it listens and `asked` every request. Before or after a push it looks for `lose`
(do it, and hang up instead of answering), `drop` (hang up and do nothing) and `hold` (do it once
`go` exists), each good for one push."""
import base64, http.server, os, subprocess, sys, time

root, key, files = sys.argv[1:]
login = "Basic " + base64.b64encode(("x-access-token:" + key).encode()).decode()
here = lambda name: os.path.join(files, name)

def once(name):
    try:
        os.remove(here(name))
        return True
    except FileNotFoundError:
        return False

class Host(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    log_message = lambda *_: None

    def body(self):
        if self.headers.get("transfer-encoding") != "chunked":
            return self.rfile.read(int(self.headers.get("content-length") or 0))
        whole = b""
        while size := int(self.rfile.readline(), 16):
            whole += self.rfile.read(size)
            self.rfile.readline()
        self.rfile.readline()
        return whole

    def answer(self, status, headers, body):
        self.send_response(status)
        for name, value in headers:
            self.send_header(name, value)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do(self):
        body = self.body()
        mine = self.headers.get("authorization") == login
        with open(here("asked"), "a") as f:
            f.write("%s %s %s\n" % (self.command, self.path, "ok" if mine else "stranger"))
        if not mine:
            return self.answer(401, [], b"")
        path, _, query = self.path.partition("?")
        pushes = path.endswith("/git-receive-pack")
        if pushes and once("drop"):
            self.close_connection = True
            return self.connection.close()
        while pushes and os.path.exists(here("hold")) and not os.path.exists(here("go")):
            time.sleep(0.02)
        env = dict(os.environ, GIT_PROJECT_ROOT=root, GIT_HTTP_EXPORT_ALL="1", REMOTE_USER="sei",
                   PATH_INFO=path, QUERY_STRING=query, REQUEST_METHOD=self.command,
                   CONTENT_TYPE=self.headers.get("content-type", ""), CONTENT_LENGTH=str(len(body)),
                   HTTP_CONTENT_ENCODING=self.headers.get("content-encoding", ""),
                   GIT_PROTOCOL=self.headers.get("git-protocol", ""))
        said = subprocess.run(["git", "http-backend"], input=body, env=env, stdout=subprocess.PIPE).stdout
        if pushes and once("lose"):
            self.close_connection = True
            return self.connection.close()
        head, _, rest = said.partition(b"\r\n\r\n")
        headers = [line.split(": ", 1) for line in head.decode().split("\r\n")]
        status = next((int(v[:3]) for n, v in headers if n == "Status"), 200)
        try:
            self.answer(status, [h for h in headers if h[0] != "Status"], rest)
        except OSError:
            pass  # Whoever asked is gone.

    do_GET = do_POST = do

server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Host)
with open(here("port.new"), "w") as f:
    f.write(str(server.server_port))
os.rename(here("port.new"), here("port"))
server.serve_forever()
