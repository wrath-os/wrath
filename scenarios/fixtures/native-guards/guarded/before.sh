#!/bin/sh
# Waits or refuses when /srv/say says to.
read -r say < /srv/say || say=go
case $say in
    wait) echo "cp2 is upgrading"; exit 75 ;;
    no) echo "it skips a version"; exit 1 ;;
esac
echo "before $WRATH_UNITS${WRATH_REBOOT:+ reboot}" >> /srv/log
