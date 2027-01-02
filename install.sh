set -eux
npm install --silent --prefix "$RUNNER_TEMP/v1" @ouro.bot/cli@latest
ls "$RUNNER_TEMP/v1/node_modules/.bin" | grep -i ouro
TAG=$(gh release list -R ourostack/ouroboros -L 60 --json tagName -q '[.[].tagName|select(startswith("v2-"))][0]')
mkdir -p "$RUNNER_TEMP/v2"; cd "$RUNNER_TEMP/v2"
gh release download "$TAG" -R ourostack/ouroboros -p "ouro-v2-$TAG-x86_64-unknown-linux-gnu.tar.gz"
tar -xz --strip-components=1 -f *.tar.gz; ls; ./ouro-v2 --version
node "$RUNNER_TEMP/v1/node_modules/.bin/ouro" --version
