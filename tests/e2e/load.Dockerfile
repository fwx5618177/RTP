# External Firefox worker. The virtual audio clock makes Web Audio usable on
# hosts without sound hardware. It needs only the two test origins and their test token.
FROM node:24-alpine
RUN apk add --no-cache firefox font-dejavu pulseaudio pulseaudio-utils && firefox --version
WORKDIR /run-load
COPY package*.json ./
RUN npm ci --ignore-scripts --no-audit --no-fund
COPY load.mjs load-sync.mjs silence.mjs firefox.mjs media-tls.mjs ./
USER node
ENV FIREFOX_BIN=/usr/bin/firefox
ENTRYPOINT ["sh","-ec","pulseaudio --daemonize=yes --exit-idle-time=-1 --log-target=stderr; pactl load-module module-null-sink sink_name=rtp rate=48000 >/dev/null; pactl set-default-sink rtp; exec node load.mjs \"$@\"","ff"]
