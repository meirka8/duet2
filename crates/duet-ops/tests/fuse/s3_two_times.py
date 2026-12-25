# SPDX-License-Identifier: MIT
"""An S3 server on port argv[1] that passes everything on to the one on port
argv[2] of this machine. It says of every object that it was uploaded three days
before the time its file has, which it gives as rclone's own metadata: with
`--use-server-modtime` rclone shows the one time, without it the other
(`scripts/data-safety-fuse.sh`)."""

import re
import sys
from datetime import datetime, timedelta
from email.utils import format_datetime, parsedate_to_datetime
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

EARLIER = timedelta(days=3)
OWN = {"content-length", "transfer-encoding", "connection", "date", "server"}


def in_list(found):
    time = datetime.fromisoformat(found[1].decode()) - EARLIER
    return b"<LastModified>" + time.isoformat().encode()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def body(self):
        if "chunked" not in self.headers.get("Transfer-Encoding", ""):
            return self.rfile.read(int(self.headers.get("Content-Length") or 0))
        body = b""
        while size := int(self.rfile.readline().split(b";")[0], 16):
            body += self.rfile.read(size)
            self.rfile.readline()
        self.rfile.readline()
        return body

    def pass_on(self):
        body = self.body()
        headers = {k: v for k, v in self.headers.items() if k.lower() != "transfer-encoding"}
        headers["Content-Length"] = str(len(body))
        server = HTTPConnection("127.0.0.1", int(sys.argv[2]))
        server.request(self.command, self.path, body, headers)
        answer = server.getresponse()
        body = answer.read()
        size = str(len(body))
        if self.command == "HEAD":
            size = answer.getheader("Content-Length", "0")
        body = re.sub(rb"<LastModified>([\d-]{10}T[\d:]{8})", in_list, body)
        self.send_response(answer.status)
        for name, value in answer.getheaders():
            if name.lower() == "last-modified":
                time = parsedate_to_datetime(value)
                self.send_header("X-Amz-Meta-Mtime", str(int(time.timestamp())))
                value = format_datetime(time - EARLIER, usegmt=True)
            if name.lower() not in OWN:
                self.send_header(name, value)
        self.send_header("Content-Length", size)
        self.end_headers()
        self.wfile.write(body)

    do_GET = do_HEAD = do_PUT = do_POST = do_DELETE = pass_on

    def log_message(self, *_):
        pass


ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), Handler).serve_forever()
