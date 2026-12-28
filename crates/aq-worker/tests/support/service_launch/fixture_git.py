#!/usr/bin/env python3
"""Run the service's aq-git socket and relay one request to the fixture peer."""
import argparse
import os
import socket

parser = argparse.ArgumentParser()
parser.add_argument("--state-dir", required=True)
parser.add_argument("--listen", required=True)
parser.add_argument("--git-executable", required=True)
parser.add_argument("command", choices=["serve"])
args = parser.parse_args()
with socket.socket(socket.AF_UNIX) as listener:
    os.umask(0o177)
    listener.bind(args.listen)
    listener.listen()
    while True:
        connection, _ = listener.accept()
        with connection, connection.makefile("rb") as request:
            line = request.readline()
            if not line:
                continue
            with socket.socket(socket.AF_UNIX) as fixture:
                fixture.connect(os.environ["AQ_FIXTURE_GIT"])
                fixture.sendall(line)
                with fixture.makefile("rb") as reply:
                    connection.sendall(reply.readline())
