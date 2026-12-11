# Build from the images directory: docker build -f pero/Dockerfile .
FROM python:3.11-slim-bookworm@sha256:ef56ae98435cc40d8a27020b0b32a9941515acd5840f0fba34858bb34dd362d1
# libs for opencv and the CUDA runtime come from the pinned wheels
RUN apt-get update && apt-get install -y --no-install-recommends libgl1 libglib2.0-0 && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY pero/requirements.txt /tmp/requirements.txt
RUN python -m venv /opt/venv && /opt/venv/bin/pip install --no-cache-dir -r /tmp/requirements.txt
ENV PATH=/opt/venv/bin:$PATH PRINTAIC_ROOT=/data HOME=/tmp
ENV PERO_RSS_MAX_GB=30
RUN mkdir -p /data/bne
COPY models /app/models
# The scripts bind loopback; inside the container they must listen on all interfaces.
RUN sed -i "s/'127.0.0.1'/'0.0.0.0'/" /app/models/bne/services/pero_service.py
ENTRYPOINT ["python", "-I", "/app/models/bne/services/pero_service.py"]
CMD ["8000"]
