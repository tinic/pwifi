#!/usr/bin/env python3
"""pwifi_web: the in-cab web app (live view, layouts, recordings, settings).

Serves the static page in ./web, camera status from pwifi_rx, per-camera
settings, and proxies MediaMTX's playback API so recordings come from the
same origin. Live video itself goes straight from the browser to MediaMTX
(WebRTC on :8889, HLS on :8888).

    python3 pwifi_web.py --port 80
"""
import argparse
import json
import os
import shutil
import urllib.parse
import urllib.request
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer

HERE = os.path.dirname(os.path.abspath(__file__))
DEFAULT_CAM = dict(label='', mirror=False, guides=False)


class Handler(SimpleHTTPRequestHandler):
    server_version = 'pwifi'

    def __init__(self, *a, **kw):
        super().__init__(*a, directory=os.path.join(HERE, 'web'), **kw)

    def log_message(self, fmt, *args):
        pass                                         # keep the journal quiet

    def send_json(self, obj, code=200):
        body = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Cache-Control', 'no-store')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def load_settings(self):
        try:
            return json.load(open(self.server.opts.settings))
        except (OSError, ValueError):
            return {'cameras': {}}

    def do_GET(self):
        u = urllib.parse.urlparse(self.path)
        q = urllib.parse.parse_qs(u.query)
        if u.path == '/api/status':
            try:
                st = json.load(open(self.server.opts.status))
            except (OSError, ValueError):
                st = {'cameras': [], 'interfaces': {}}
            settings = self.load_settings()
            for c in st.get('cameras', []):
                c.update({**DEFAULT_CAM, **settings['cameras'].get(c['name'], {})})
            return self.send_json(st)
        if u.path == '/api/recordings':
            cam = q.get('cam', [''])[0]
            if not cam.startswith('cam') or not cam[3:].isdigit():
                return self.send_json({'error': 'bad camera'}, 400)
            try:
                with urllib.request.urlopen('%s/list?path=%s' % (self.server.opts.playback, cam), timeout=5) as r:
                    return self.send_json(json.load(r))
            except Exception as e:                    # no recordings yet -> MediaMTX answers 404
                return self.send_json([] if '404' in str(e) else {'error': str(e)})
        if u.path == '/api/recording':
            cam = q.get('cam', [''])[0]
            if not cam.startswith('cam') or not cam[3:].isdigit():
                return self.send_json({'error': 'bad camera'}, 400)
            qs = urllib.parse.urlencode({'path': cam, 'start': q.get('start', [''])[0],
                                         'duration': q.get('duration', ['60'])[0], 'format': 'mp4'})
            try:
                r = urllib.request.urlopen('%s/get?%s' % (self.server.opts.playback, qs), timeout=30)
            except Exception as e:
                return self.send_json({'error': str(e)}, 502)
            self.send_response(200)
            self.send_header('Content-Type', 'video/mp4')
            if q.get('download'):
                self.send_header('Content-Disposition', 'attachment; filename="%s_%s.mp4"' % (
                    cam, q.get('start', [''])[0].replace(':', '-')))
            self.end_headers()
            try:
                shutil.copyfileobj(r, self.wfile, 64 * 1024)
            except (BrokenPipeError, ConnectionResetError):
                pass
            return
        return super().do_GET()

    def do_POST(self):
        u = urllib.parse.urlparse(self.path)
        if u.path != '/api/settings':
            return self.send_json({'error': 'not found'}, 404)
        n = int(self.headers.get('Content-Length', '0'))
        try:
            body = json.loads(self.rfile.read(min(n, 65536)))
            cam = body['cam']
            assert cam.startswith('cam') and cam[3:].isdigit()
        except Exception:
            return self.send_json({'error': 'bad request'}, 400)
        settings = self.load_settings()
        cur = {**DEFAULT_CAM, **settings['cameras'].get(cam, {})}
        if 'label' in body:
            cur['label'] = str(body['label'])[:40]
        for k in ('mirror', 'guides'):
            if k in body:
                cur[k] = bool(body[k])
        settings['cameras'][cam] = cur
        tmp = self.server.opts.settings + '.tmp'
        with open(tmp, 'w') as f:
            json.dump(settings, f, indent=1)
        os.replace(tmp, self.server.opts.settings)
        return self.send_json(cur)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--port', type=int, default=80)
    ap.add_argument('--status', default='/run/pwifi/status.json')
    ap.add_argument('--settings', default='/var/lib/pwifi/settings.json')
    ap.add_argument('--playback', default='http://127.0.0.1:9996')
    opts = ap.parse_args()
    srv = ThreadingHTTPServer(('', opts.port), Handler)
    srv.opts = opts
    print('pwifi web on port %d' % opts.port, flush=True)
    srv.serve_forever()


if __name__ == '__main__':
    main()
