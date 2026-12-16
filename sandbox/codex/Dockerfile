FROM python:3.13-slim-trixie@sha256:168d3a5d10f2152f8e8d77b6843ac82c22a846cfefeef7afdf9aa630404e82a7 AS unpack
COPY codex.tgz llama.tgz gomp.deb /tmp/
RUN mkdir -p /out/opt/llama /out/usr/local/bin && \
    tar -xzf /tmp/codex.tgz --strip-components=4 -C /out/usr/local/bin --wildcards 'package/vendor/*/bin/codex' && \
    tar -xzf /tmp/llama.tgz --strip-components=1 -C /out/opt/llama --wildcards '*/llama-server' '*/lib*.so*' && \
    dpkg-deb -x /tmp/gomp.deb /out

FROM python:3.13-slim-trixie@sha256:168d3a5d10f2152f8e8d77b6843ac82c22a846cfefeef7afdf9aa630404e82a7
COPY --from=unpack /out/ /
COPY model.gguf /opt/model.gguf
COPY agent.py config.toml intent.schema.json instructions.txt /opt/agent/
ENV HOME=/work CODEX_HOME=/work/.codex
USER 65532:65532
WORKDIR /work
ENTRYPOINT ["python", "-I", "-B", "/opt/agent/agent.py"]
