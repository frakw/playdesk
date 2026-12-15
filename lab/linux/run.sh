#!/bin/sh
# 在容器裡：開 Xvfb、D-Bus 工作階段、AT-SPI，啟動 playdesk host，再執行傳進來的指令
Xvfb :99 -screen 0 1280x800x24 >/dev/null 2>&1 &
sleep 1
exec dbus-run-session -- sh -c "/usr/libexec/at-spi-bus-launcher --launch-immediately >/dev/null 2>&1 & sleep 1; /opt/playdesk host >/tmp/host.log 2>&1 & sleep 1; $*"
