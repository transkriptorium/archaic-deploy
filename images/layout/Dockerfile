# Build from the images directory: docker build -f layout/Dockerfile .
FROM nvidia/cuda:12.9.1-runtime-ubuntu24.04@sha256:1287141d283b8f06f45681b56a48a85791398c615888b1f96bfb9fc981392d98
RUN apt-get update && apt-get install -y --no-install-recommends python3 python3-venv && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY layout/requirements.txt /tmp/requirements.txt
RUN python3 -m venv /opt/venv && /opt/venv/bin/pip install --no-cache-dir -r /tmp/requirements.txt
ENV PATH=/opt/venv/bin:$PATH PRINTAIC_ROOT=/data HOME=/tmp
ENV PADDLE_PDX_CACHE_HOME=/data/models/paddlex
COPY models /app/models
# The scripts bind loopback; inside the container they must listen on all interfaces.
RUN sed -i "s/'127.0.0.1'/'0.0.0.0'/" /app/models/bne/services/layout_service.py
ENTRYPOINT ["python", "-I", "/app/models/bne/services/layout_service.py"]
CMD ["8000"]
