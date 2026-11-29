FROM ubuntu:24.04

RUN apt-get -o Acquire::Retries=3 update && \
    DEBIAN_FRONTEND=noninteractive apt-get -o Acquire::Retries=3 install -y --no-install-recommends \
        openssh-server python3 git ca-certificates && \
    rm -rf /var/lib/apt/lists/* && \
    mkdir -p /run/sshd && \
    useradd -m -s /bin/bash agentuser && \
    mkdir -p /home/agentuser/.ssh /home/agentuser/project && \
    chmod 700 /home/agentuser/.ssh && \
    chown -R agentuser:agentuser /home/agentuser

RUN printf '%s\n' \
    'Port 2222' \
    'ListenAddress 0.0.0.0' \
    'PubkeyAuthentication yes' \
    'PasswordAuthentication no' \
    'KbdInteractiveAuthentication no' \
    'AllowTcpForwarding no' \
    'AllowAgentForwarding no' \
    'X11Forwarding no' \
    'PermitRootLogin no' \
    'UsePAM yes' \
    > /etc/ssh/sshd_config.d/remote-agents-test.conf

EXPOSE 2222
CMD ["/usr/sbin/sshd", "-D", "-e"]
