FROM node:22-trixie-slim
RUN apt-get update -qq && apt-get install -y -qq git procps python3 make g++ >/dev/null
COPY ouro.tgz /ouro.tgz
RUN mkdir /ouro && cd /ouro && npm init -y >/dev/null && npm install --omit=dev --omit=optional --no-audit --no-fund /ouro.tgz 2>&1 | tail -3 && npm install --omit=optional --no-audit --no-fund libsodium-wrappers 2>&1 | tail -2
COPY harness.cjs job.cjs watch2.py kvm-launcher.js /t/
