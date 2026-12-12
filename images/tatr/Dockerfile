# Build from the images directory: docker build -f tatr/Dockerfile .
FROM nvidia/cuda:12.8.1-runtime-ubuntu24.04@sha256:ebef3c171eeef0298e4eb2e4be843105edf3b8b0ac45e0b43acee358e8046867
RUN apt-get update && apt-get install -y --no-install-recommends python3 python3-venv && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY tatr/requirements.txt /tmp/requirements.txt
RUN python3 -m venv /opt/venv && /opt/venv/bin/pip install --no-cache-dir -r /tmp/requirements.txt
# Fail the build, not the run, on a missing system library (libcuda comes from the NVIDIA runtime).
RUN ls /opt/venv/lib/python3*/site-packages/torch/lib/libtorch_cpu.so && ! ldd /opt/venv/lib/python3*/site-packages/torch/lib/libtorch_*.so | grep "not found" | grep -v libcuda
ENV PATH=/opt/venv/bin:$PATH PRINTAIC_ROOT=/data HOME=/tmp
ENV HF_HOME=/data/models/hf HF_HUB_OFFLINE=1
COPY models /app/models
# The scripts bind loopback; inside the container they must listen on all interfaces.
RUN sed -i "s/'127.0.0.1'/'0.0.0.0'/" /app/models/bne/services/tatr_service.py && grep -q "0.0.0.0" /app/models/bne/services/tatr_service.py
ARG UID=1000
ARG GID=1000
# -o: the Ubuntu bases already own 1000. The mounted /data must be writable by this UID.
RUN groupadd -o -g ${GID} svc && useradd -o -u ${UID} -g ${GID} -M -s /usr/sbin/nologin svc
USER ${UID}:${GID}
ENTRYPOINT ["python", "-I", "/app/models/bne/services/tatr_service.py"]
CMD ["8000"]
