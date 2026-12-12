# Build from the images directory: docker build -f layout/Dockerfile .
FROM nvidia/cuda:12.9.1-runtime-ubuntu24.04@sha256:1287141d283b8f06f45681b56a48a85791398c615888b1f96bfb9fc981392d98
RUN apt-get update && apt-get install -y --no-install-recommends python3 python3-venv libgl1 libglib2.0-0 libgomp1 && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY layout/requirements.txt /tmp/requirements.txt
RUN python3 -m venv /opt/venv && /opt/venv/bin/pip install --no-cache-dir -r /tmp/requirements.txt
# Fail the build, not the run, on a missing system library. libcuda comes from the NVIDIA runtime; no GPU is needed here.
RUN /opt/venv/bin/python -c "import cv2" && lib=$(ls /opt/venv/lib/python3*/site-packages/paddle/base/libpaddle.so) && ! ldd "$lib" | grep "not found" | grep -v libcuda
ENV PATH=/opt/venv/bin:$PATH PRINTAIC_ROOT=/data HOME=/tmp
ENV PADDLE_PDX_CACHE_HOME=/data/models/paddlex
COPY models /app/models
# The scripts bind loopback; inside the container they must listen on all interfaces.
RUN sed -i "s/'127.0.0.1'/'0.0.0.0'/" /app/models/bne/services/layout_service.py && grep -q "0.0.0.0" /app/models/bne/services/layout_service.py
ARG UID=1000
ARG GID=1000
# -o: the Ubuntu bases already own 1000. The mounted /data must be writable by this UID.
RUN groupadd -o -g ${GID} svc && useradd -o -u ${UID} -g ${GID} -M -s /usr/sbin/nologin svc
USER ${UID}:${GID}
ENTRYPOINT ["python", "-I", "/app/models/bne/services/layout_service.py"]
CMD ["8000"]
