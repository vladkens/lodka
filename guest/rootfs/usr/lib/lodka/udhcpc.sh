#!/bin/sh
# udhcpc's hook: eth0's address, the default route and DNS from the vmnet network's lease.
case $1 in
  deconfig) ip -4 addr flush dev "$interface" ;;
  bound | renew)
    [ "$1" = bound ] && ip -4 addr flush dev "$interface"
    ip addr replace "$ip/${mask:-24}" dev "$interface"
    ip route replace default via "${router%% *}" dev "$interface"
    # Whole or not at all: dockerd starts once it names a server.
    : >/etc/resolv.conf.new
    for x in $dns; do echo "nameserver $x" >>/etc/resolv.conf.new; done
    [ -n "$domain" ] && echo "search $domain" >>/etc/resolv.conf.new
    mv /etc/resolv.conf.new /etc/resolv.conf
    ;;
esac
exit 0
