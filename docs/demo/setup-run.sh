#!/usr/bin/env bash
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive

apt-get update -qq
apt-get install -y -qq git curl ffmpeg python3 ca-certificates fonts-dejavu-core >/dev/null

# gh, vhs, prloom binaries
curl -sL https://github.com/cli/cli/releases/download/v2.108.0/gh_2.108.0_linux_amd64.tar.gz | tar -xz -C /tmp
install /tmp/gh_2.108.0_linux_amd64/bin/gh /usr/local/bin/gh

curl -sL https://github.com/charmbracelet/vhs/releases/download/v2.0.1/vhs_2.0.1_Linux_x86_64.tar.gz | tar -xz -C /tmp
install "$(find /tmp -maxdepth 2 -name vhs -type f | head -1)" /usr/local/bin/vhs

curl -sL https://github.com/LWWZH/prloom/releases/download/v0.1.1/prloom-x86_64-unknown-linux-gnu.tar.gz | tar -xz -C /tmp
install "$(find /tmp -maxdepth 2 -name prloom -type f | head -1)" /usr/local/bin/prloom

chmod +x /work/stubbin/opencode
export PATH="/work/stubbin:$PATH"

mkdir -p /root/.config/gh
sed "s/__TOKEN__/$(cat /work/host-token.txt)/" /work/hosts-template.yml > /root/.config/gh/hosts.yml
gh auth setup-git
gh auth status

git config --global user.name "LWWZH"
git config --global user.email "LWWZH@users.noreply.github.com"
git config --global init.defaultBranch main

cd /work
rm -rf /work/prloom-demo /work/demo.mp4
gh repo clone LWWZH/prloom-demo prloom-demo
cd /work/prloom-demo
git checkout demo/failing-ci

echo "=== setup done, recording ==="
vhs /work/demo.tape
echo "=== recording finished ==="
ls -la /work/demo.mp4
