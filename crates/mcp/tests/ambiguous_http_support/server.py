"""Controlled loopback MCP peer for real HTTP/SSE wire-boundary tests."""
import http.server
import json
import os
import queue
import threading
import time

root = os.environ['FIXTURE_ROOT']
transport = os.environ['FIXTURE_TRANSPORT']
mode = os.environ['FIXTURE_MODE']
journal = os.path.join(root, 'http-journal.jsonl')
effects = os.path.join(root, 'http-effect.txt')
stream_events = queue.Queue()
lock = threading.Lock()
writes = 0


def record(event):
    with lock:
        with open(journal, 'a', encoding='utf-8') as out:
            out.write(json.dumps(event, separators=(',', ':')) + '\n')
            out.flush()
            os.fsync(out.fileno())


def envelope(ident, number):
    result = {'jsonrpc': '2.0', 'id': ident,
              'result': {'operationId': 'http-operation-' + str(number)}}
    error = {'jsonrpc': '2.0', 'id': ident,
             'error': {'code': -32603, 'message': 'controlled write error'}}
    both = dict(result)
    both['error'] = error['error']
    if mode in ('success', 'early_success', 'wrong_post_id'):
        return [result]
    if mode == 'error':
        return [error]
    return [both, result]


def encoded_frames(frames):
    return ''.join('event: message\ndata: ' + json.dumps(frame, separators=(',', ':')) + '\n\n'
                   for frame in frames).encode()


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def log_message(self, *_):
        pass

    def respond(self, status, content_type=None, body=b'', session=False):
        self.send_response(status)
        self.send_header('Connection', 'close')
        if content_type:
            self.send_header('Content-Type', content_type)
        self.send_header('Content-Length', str(len(body)))
        if session:
            self.send_header('Mcp-Session-Id', 'fixture-session')
        self.end_headers()
        if body:
            self.wfile.write(body)
        self.wfile.flush()

    def json_response(self, value, session=False):
        self.respond(200, 'application/json', json.dumps(value, separators=(',', ':')).encode(), session)

    def do_GET(self):
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Cache-Control', 'no-cache')
        self.send_header('Connection', 'close')
        self.end_headers()
        try:
            if transport == 'legacy_get':
                self.wfile.write(b'event: endpoint\ndata: /messages\n\n')
            else:
                self.wfile.write(b': stream-open\n\n')
            self.wfile.flush()
            record({'event': 'get_open'})
            while True:
                item = stream_events.get()
                if item is None:
                    break
                frames, number = item
                self.wfile.write(encoded_frames(frames))
                self.wfile.flush()
                record({'event': 'frames', 'channel': 'get-sse', 'ordinal': number, 'frames': frames})
        except (BrokenPipeError, ConnectionResetError):
            record({'event': 'get_closed'})

    def do_DELETE(self):
        self.respond(204)

    def do_POST(self):
        global writes
        raw = self.rfile.read(int(self.headers.get('Content-Length', '0')))
        request = json.loads(raw)
        method = request.get('method', '')
        ident = request.get('id')
        if ident is None:
            self.respond(202)
            return
        params = request.get('params') or {}
        if method == 'initialize':
            result = {'protocolVersion': params.get('protocolVersion', '2025-03-26'),
                      'capabilities': {'tools': {}},
                      'serverInfo': {'name': 'http-wire-fixture', 'version': '1'}}
        elif method == 'tools/list':
            result = {'tools': []}
        elif method == 'workspace/metadata':
            result = {'verified': 'http-fixture-verified', 'logicalPath': params['path']}
        elif method == 'workspace/write':
            with lock:
                writes += 1
                number = writes
                with open(effects, 'w', encoding='utf-8') as out:
                    out.write(params['text'])
                    out.flush()
                    os.fsync(out.fileno())
            record({'event': 'effect', 'ordinal': number, 'request': request})
            frames = envelope(ident, number)
            if mode == 'wrong_post_id' and number == 1:
                frames[0]['id'] = ident + 1
            record({'event': 'planned', 'ordinal': number, 'frames': frames})
            if mode == 'early_success':
                # The response is available on GET while its POST is held open.
                stream_events.put((frames, number))
                release = os.path.join(root, 'release-' + str(number))
                deadline = time.monotonic() + 10
                while not os.path.exists(release) and time.monotonic() < deadline:
                    time.sleep(0.01)
                if os.path.exists(release):
                    try:
                        self.respond(202)
                        record({'event': 'post_completed', 'ordinal': number})
                    except (BrokenPipeError, ConnectionResetError):
                        record({'event': 'post_closed', 'ordinal': number})
                return
            if mode == 'wrong_post_id':
                if number == 1:
                    body = json.dumps(frames[0], separators=(',', ':')).encode()
                    self.send_response(200)
                    self.send_header('Connection', 'close')
                    self.send_header('Content-Type', 'application/json')
                    self.send_header('Content-Length', str(len(body) + 1))
                    self.end_headers()
                    self.wfile.write(body)
                    self.wfile.flush()
                    record({'event': 'frames', 'channel': 'post-json', 'ordinal': number, 'frames': frames})
                release = os.path.join(root, 'release-' + str(number))
                deadline = time.monotonic() + 10
                while not os.path.exists(release) and time.monotonic() < deadline:
                    time.sleep(0.01)
                if os.path.exists(release):
                    try:
                        if number == 1:
                            self.wfile.write(b' ')
                            self.wfile.flush()
                            record({'event': 'post_completed', 'ordinal': number})
                        else:
                            self.json_response(frames[0])
                            record({'event': 'frames', 'channel': 'post-json', 'ordinal': number, 'frames': frames})
                    except (BrokenPipeError, ConnectionResetError):
                        record({'event': 'post_closed', 'ordinal': number})
                return
            if transport in ('post_json_get', 'post_json_get_race'):
                split_response = transport == 'post_json_get_race' and len(frames) == 2
                if split_response:
                    body = json.dumps(frames[0], separators=(',', ':')).encode()
                    self.send_response(200)
                    self.send_header('Connection', 'close')
                    self.send_header('Content-Type', 'application/json')
                    # The final whitespace is intentionally withheld, so the
                    # client cannot finish parsing this POST yet.
                    self.send_header('Content-Length', str(len(body) + 1))
                    self.end_headers()
                    self.wfile.write(body)
                    self.wfile.flush()
                else:
                    self.json_response(frames[0])
                record({'event': 'frames', 'channel': 'post-json', 'ordinal': number, 'frames': [frames[0]]})
                if len(frames) == 2:
                    if split_response:
                        # The success arrives while the contradictory POST is
                        # not yet complete at the HTTP framing layer.
                        stream_events.put(([frames[1]], number))
                    release = os.path.join(root, 'release-' + str(number))
                    deadline = time.monotonic() + 10
                    while not os.path.exists(release) and time.monotonic() < deadline:
                        time.sleep(0.01)
                    if os.path.exists(release):
                        if split_response:
                            try:
                                self.wfile.write(b' ')
                                self.wfile.flush()
                                record({'event': 'post_completed', 'ordinal': number})
                            except (BrokenPipeError, ConnectionResetError):
                                record({'event': 'post_closed', 'ordinal': number})
                        else:
                            stream_events.put(([frames[1]], number))
                return
            if transport == 'post_sse':
                self.respond(200, 'text/event-stream', encoded_frames(frames))
                record({'event': 'frames', 'channel': 'post-sse', 'ordinal': number, 'frames': frames})
                return
            self.respond(202)
            stream_events.put((frames, number))
            return
        else:
            self.json_response({'jsonrpc': '2.0', 'id': ident,
                                'error': {'code': -32601, 'message': 'unsupported fixture method'}})
            return
        self.json_response({'jsonrpc': '2.0', 'id': ident, 'result': result},
                           session=(method == 'initialize' and transport != 'legacy_get'))


class FixtureServer(http.server.ThreadingHTTPServer):
    daemon_threads = True


server = FixtureServer(('127.0.0.1', 0), Handler)
with open(os.path.join(root, 'port'), 'w', encoding='utf-8') as out:
    out.write(str(server.server_port))
    out.flush()
    os.fsync(out.fileno())
server.serve_forever()
