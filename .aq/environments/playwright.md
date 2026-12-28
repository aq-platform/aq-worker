---
name: playwright
default: false
provides: [node, playwright, chromium]
---

## Install
- sh -c 'apt-get update && apt-get install -y --no-install-recommends ca-certificates curl xz-utils && rm -rf /var/lib/apt/lists/*'
- sh -c 'curl -fsSL https://nodejs.org/dist/v24.11.0/node-v24.11.0-linux-x64.tar.xz -o /tmp/aq-browser-node.tar.xz && echo "46da9a098973ab7ba4fca76945581ecb2eaf468de347173897044382f10e0a0a  /tmp/aq-browser-node.tar.xz" | sha256sum -c - && tar -xJf /tmp/aq-browser-node.tar.xz -C /usr/local --strip-components=1 && rm /tmp/aq-browser-node.tar.xz'
- sh -c 'npm_config_cache=/tmp/aq-browser-npm npm install --prefix /opt/aq-browser --save-exact --no-audit --no-fund @playwright/test@1.64.1 && rm -rf /tmp/aq-browser-npm'
- sh -c 'PLAYWRIGHT_BROWSERS_PATH=/opt/aq-browser/browsers /opt/aq-browser/node_modules/.bin/playwright install --with-deps chromium && chmod -R a+rX /opt/aq-browser && rm -rf /var/lib/apt/lists/*'

## Check
- test "$(node --version)" = v24.11.0
- test "$(/opt/aq-browser/node_modules/.bin/playwright --version)" = 'Version 1.64.1'
