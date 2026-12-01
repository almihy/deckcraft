#!/bin/sh
# Mint the demo's session tokens (A, B and C editing deck "demo") with the session server's own
# `token` command; the server must run with the same DECKCRAFT_SESSION_SECRET.
# usage: DECKCRAFT_SESSION_SECRET=… sh mint.sh path/to/deckcraft-server > tokens.json
set -e
bin=${1:-deckcraft-server}
a=$("$bin" token --deck demo --sub person-a --name "Ada" --role edit --ttl 86400)
b=$("$bin" token --deck demo --sub person-b --name "Ben" --role edit --ttl 86400)
c=$("$bin" token --deck demo --sub person-c --name "Cleo" --role edit --ttl 86400)
printf '{"A":"%s","B":"%s","C":"%s"}\n' "$a" "$b" "$c"
