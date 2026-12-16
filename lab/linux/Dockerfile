# playdesk lab：無頭 Linux 桌面（Xvfb + D-Bus + AT-SPI）與 GTK 範例程式
FROM debian:bookworm-slim
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      xvfb dbus dbus-x11 at-spi2-core gtk-3-examples python3 python3-gi gir1.2-gtk-3.0 fonts-noto-cjk procps ca-certificates \
    && rm -rf /var/lib/apt/lists/*
ENV DISPLAY=:99 NO_AT_BRIDGE=0
