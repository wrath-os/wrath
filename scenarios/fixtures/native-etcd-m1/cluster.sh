#!/bin/sh
# What a person could have instead of one command per machine, to see how it feels:
#
#   cluster.sh create prod m1 m2 m3
#   cluster.sh add m4 m1        m4 joins the cluster m1 is in
#   cluster.sh status m1 m2 m3
#
# It runs only commands the machines have, through their agents, and knows nothing itself.
set -eu
on() { machine=$1; shift; timeout 90 wrath --host "$machine" etcd "$@"; }
add() { # add MACHINE MEMBER
    asked=$(on "$1" request)
    answer=$(on "$2" admit "$asked")
    on "$1" join "$answer"
}
doing=$1
shift
case $doing in
    create)
        name=$1 first=$2
        shift 2
        on "$first" create "$name"
        for machine; do
            add "$machine" "$first"
        done
        ;;
    add) add "$1" "$2" ;;
    status)
        for machine; do
            said=$(timeout 15 wrath --host "$machine" etcd report --show 2>/dev/null) ||
                said='{"message": "not reached"}'
            echo "$said" | jq -c --arg machine "$machine" '{machine: $machine} + .'
        done | jq -rs '
            (map(select(.members)) | max_by(.sees | length)) as $best
            | (map(.leader // empty) | unique) as $leaders
            | "\($best.cluster // "no cluster"): \(
                if ($leaders | length) == 1 then "goes on, led by \($leaders[0])"
                elif ($leaders | length) > 1 then "members disagree about who leads"
                else "stopped, as too few members are left" end)",
                (.[] | "  \(.machine)  \(.message)")'
        ;;
esac
