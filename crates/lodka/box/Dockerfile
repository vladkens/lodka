# The agent's container in a box: Node on Debian, git, Python, build tools and the Docker CLI,
# which reaches the box's dockerd. Built in the box, through lodka's proxy; the user's agents go
# in with npm, into the home folder, a volume that outlives the image.
FROM node:24-trixie-slim
RUN apt-get update \
  && apt-get install -y --no-install-recommends ca-certificates curl git less procps jq unzip \
    openssh-client ripgrep python3 python3-pip python3-venv build-essential sudo \
    docker-cli docker-buildx docker-compose \
  && rm -rf /var/lib/apt/lists/* \
  && echo 'node ALL=(ALL) NOPASSWD:ALL' > /etc/sudoers.d/node \
  && echo 'Defaults env_keep += "http_proxy https_proxy no_proxy HTTP_PROXY HTTPS_PROXY NO_PROXY"' \
    >> /etc/sudoers.d/node \
  && mkdir -p /work /home/node/.docker \
  && echo '{"proxies":{"default":{"httpProxy":"http://10.0.2.2:3128","httpsProxy":"http://10.0.2.2:3128","noProxy":"localhost,127.0.0.1"}}}' \
    > /home/node/.docker/config.json \
  && chown -R node:node /work /home/node
ENV NPM_CONFIG_PREFIX=/home/node/.local PATH=/home/node/.local/bin:$PATH LANG=C.UTF-8
USER node
WORKDIR /work
