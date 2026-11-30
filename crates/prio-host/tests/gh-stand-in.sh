#!/bin/sh
# A stand-in for the GitHub command-line program, for the tests of the
# transport that runs it. It is not that program and it reaches nothing: it
# prints what the path it is given asks for, in the form `gh api --include`
# is understood to print.
#
# The path is the last argument. A body, if there is one, is on standard
# input.

for argument in "$@"; do
  path=$argument
done

respond() {
  printf 'HTTP/2.0 %s\nContent-Type: %s\r\n\r\n' "$1" "$2"
}

case "$path" in
  /stand-in/echo)
    # What it was run with: each argument, the body, and what its
    # environment told it.
    respond '200 OK' 'text/plain'
    for argument in "$@"; do
      printf 'argument: %s\n' "$argument"
    done
    printf 'body: '
    cat
    printf '\nNO_COLOR=%s GH_PROMPT_DISABLED=%s\n' "${NO_COLOR-}" "${GH_PROMPT_DISABLED-}"
    ;;
  /stand-in/created)
    respond '201 Created' 'application/json; charset=utf-8'
    printf '{"number": 7, "received": '
    cat
    printf '}'
    ;;
  /stand-in/missing)
    respond '404 Not Found' 'application/json; charset=utf-8'
    printf '{"message": "Not Found"}'
    echo 'gh: Not Found (HTTP 404)' >&2
    exit 1
    ;;
  /stand-in/moved)
    respond '301 Moved Permanently' 'text/html'
    echo 'gh: HTTP 301' >&2
    exit 1
    ;;
  /stand-in/silent)
    echo 'gh: the stand-in was told to fail without an answer' >&2
    exit 1
    ;;
  /stand-in/cut-short)
    respond '201 Created' 'application/json; charset=utf-8'
    printf '{"number": 7, "html_ur'
    exit 1
    ;;
  /stand-in/slow)
    exec sleep 60
    ;;
  graphql)
    respond '200 OK' 'application/json; charset=utf-8'
    printf '{"data": {"asked": "graphql"}}'
    ;;
  *)
    echo "gh stand-in: nothing is prepared for $path" >&2
    exit 2
    ;;
esac
