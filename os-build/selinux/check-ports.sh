#!/bin/bash
# Names each port that a listener of Sōzu uses and that SELinux will not let it open, with
# the command that allows it. The RPM runs it at the end of an installation; it changes
# nothing and always succeeds.
#
#   check-ports [file...]
#
# Without arguments, it reads the configuration files of /etc/sozu and the states saved in
# /var/lib/sozu. It does not see a listener that is in neither, such as one that
# `sozu listener` added since the last `sozu state save`, nor listeners written as an
# inline array in the configuration file.
set -uo pipefail

if [ $# -eq 0 ]; then
  shopt -s nullglob
  set -- /etc/sozu/*.toml /var/lib/sozu/*.json
fi

# listener_ports <file>: one "tcp 80" or "udp 53" a line
listener_ports() {
  case $1 in
    *.json)
      grep -aoE '"ADD_(HTTPS?|TCP|UDP)_LISTENER":\{"address":\{"ip":\{"inner":\{[^}]*\}+,"port":[0-9]+' "$1" |
        sed -E 's/^"ADD_UDP.*:/udp /;t;s/.*:/tcp /'
      ;;
    *)
      # The `address` of each [[listeners]] table, with its `protocol`.
      awk '
        function flush() { if (port != "") print protocol, port; port = ""; protocol = "tcp" }
        /^[ \t]*\[/ { flush(); listener = /^[ \t]*\[\[[ \t]*listeners[ \t]*\]\]/ }
        listener && /^[ \t]*protocol[ \t]*=[ \t]*["\x27]udp["\x27]/ { protocol = "udp" }
        listener && /^[ \t]*address[ \t]*=/ && match($0, /:[0-9]+["\x27]/) {
          port = substr($0, RSTART + 1, RLENGTH - 2)
        }
        END { flush() }
      ' "$1"
      ;;
  esac
}

# Without SELinux, or without the module, the boolean does not exist: nothing is refused.
any=$(getsebool sozu_bind_any 2> /dev/null) || exit 0
[ "$any" != 'sozu_bind_any --> on' ] || exit 0

wanted=$(for file; do [ -f "$file" ] && listener_ports "$file"; done | sort -u)
[ -n "$wanted" ] || exit 0
types=$(semanage port -l -n 2> /dev/null)
[ -n "$types" ] || exit 0

# For each port: nothing when it is allowed, its type when it has one of its own, `-` when
# it has none.
refused=$(awk '
  NR == FNR {
    n = split($0, field, /[ \t,]+/)
    allowed = $1 == "http_port_t" || ($1 == "http_cache_port_t" && $2 == "tcp")
    for (i = 3; i <= n; i++) {
      if (field[i] == "") continue
      bounds = split(field[i], bound, "-")
      if (bounds == 1) { own[$2, field[i]] = $1; bound[2] = bound[1] }
      if (allowed) { ranges++; proto[ranges] = $2; low[ranges] = bound[1]; high[ranges] = bound[2] }
    }
    next
  }
  {
    for (i = 1; i <= ranges; i++)
      if (proto[i] == $1 && $2 + 0 >= low[i] + 0 && $2 + 0 <= high[i] + 0) next
    print (($1, $2) in own ? own[$1, $2] : "-"), $1, $2
  }
' <(echo "$types") <(echo "$wanted"))
[ -n "$refused" ] || exit 0

echo "WARNING: SELinux will not let Sōzu open these ports, which its configuration or its"
echo "saved state uses. Those that are open stay so until Sōzu or a worker starts again."
echo "Before \`sozu upgrade\` or a restart, check that each one is yours, then allow it:"
echo
while read -r type protocol port; do
  if [ "$type" = - ]; then
    echo "  semanage port -a -t http_port_t -p $protocol $port"
  else
    # A command to paste would take the port from the service that it was given to.
    echo "  $protocol port $port has the type $type, which another service can need: see"
    echo "    \"Running Sōzu from the RPM with SELinux\" in doc/recipes.md"
  fi
done <<< "$refused"
exit 0
