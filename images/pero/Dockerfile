# Build from the images directory: docker build -f pero/Dockerfile .
FROM python:3.11-slim-bookworm@sha256:ef56ae98435cc40d8a27020b0b32a9941515acd5840f0fba34858bb34dd362d1
# libs for opencv and the CUDA runtime come from the pinned wheels
RUN apt-get update && apt-get install -y --no-install-recommends libgl1 libglib2.0-0 && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY pero/requirements.txt /tmp/requirements.txt
# One layer per heavy wheel group (each under ~2 GB): the registry copies a layer blob whole when it stores it.
RUN python -m venv /opt/venv
RUN grep -E '^(--|nvidia-cublas|nvidia-cusparse)' /tmp/requirements.txt > /tmp/r.txt && /opt/venv/bin/pip install --no-cache-dir --no-deps -r /tmp/r.txt && rm /tmp/r.txt
RUN grep -E '^(--|nvidia-cudnn|nvidia-cufft)' /tmp/requirements.txt > /tmp/r.txt && /opt/venv/bin/pip install --no-cache-dir --no-deps -r /tmp/r.txt && rm /tmp/r.txt
RUN grep -E '^(--|nvidia-(cuda|cufile|curand|cusolver|nccl|nvjitlink|nvshmem|nvtx))' /tmp/requirements.txt > /tmp/r.txt && /opt/venv/bin/pip install --no-cache-dir --no-deps -r /tmp/r.txt && rm /tmp/r.txt
RUN grep -E '^(--|triton)' /tmp/requirements.txt > /tmp/r.txt && /opt/venv/bin/pip install --no-cache-dir --no-deps -r /tmp/r.txt && rm /tmp/r.txt
RUN grep -E '^(--|torch==)' /tmp/requirements.txt > /tmp/r.txt && /opt/venv/bin/pip install --no-cache-dir --no-deps -r /tmp/r.txt && rm /tmp/r.txt
# The full lock last: the staged wheels are already satisfied, this installs the rest and checks resolution.
RUN /opt/venv/bin/pip install --no-cache-dir -r /tmp/requirements.txt
# Fail the build, not the run, on a missing system library (libcuda comes from the NVIDIA runtime).
RUN ls /opt/venv/lib/python3*/site-packages/torch/lib/libtorch_cpu.so && ! ldd /opt/venv/lib/python3*/site-packages/torch/lib/libtorch_*.so | grep "not found" | grep -v libcuda
# pero-ocr 0.7.0 iterates a shapely MultiPolygon, which shapely 2 forbids ("'MultiPolygon' object is not iterable", HTTP 500).
RUN f=$(ls /opt/venv/lib/python3*/site-packages/pero_ocr/layout_engines/cnn_layout_engine.py) && sed -i 's/for poly in region_poly:/for poly in region_poly.geoms:/' "$f" && grep -q "in region_poly.geoms:" "$f"
ENV PATH=/opt/venv/bin:$PATH PRINTAIC_ROOT=/data HOME=/tmp
ENV PERO_RSS_MAX_GB=30
COPY models /app/models
# The scripts bind loopback; inside the container they must listen on all interfaces.
RUN sed -i "s/'127.0.0.1'/'0.0.0.0'/" /app/models/bne/services/pero_service.py && grep -q "0.0.0.0" /app/models/bne/services/pero_service.py
ARG UID=1000
ARG GID=1000
# -o: the Ubuntu bases already own 1000. The mounted /data must be writable by this UID.
RUN groupadd -o -g ${GID} svc && useradd -o -u ${UID} -g ${GID} -M -s /usr/sbin/nologin svc
USER ${UID}:${GID}
ENTRYPOINT ["python", "-I", "/app/models/bne/services/pero_service.py"]
CMD ["8000"]
