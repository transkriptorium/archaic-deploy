# Build from the images directory: docker build -f kraken/Dockerfile .
FROM python:3.11-slim-bookworm@sha256:ef56ae98435cc40d8a27020b0b32a9941515acd5840f0fba34858bb34dd362d1
RUN apt-get update && apt-get install -y --no-install-recommends libgl1 libglib2.0-0 libgomp1 && rm -rf /var/lib/apt/lists/*
WORKDIR /app
# requirements.txt is a full lock; --no-deps because kraken 5.3.0 declares torch~=2.4 but the reference runs it on 2.7.1.
COPY kraken/requirements.txt /tmp/requirements.txt
RUN python -m venv /opt/venv && /opt/venv/bin/pip install --no-cache-dir --no-deps -r /tmp/requirements.txt
# Fail the build, not the run, if the bundled default model is missing.
ENV PATH=/opt/venv/bin:$PATH HOME=/tmp
RUN python -c "from importlib import resources; assert resources.files('kraken').joinpath('blla.mlmodel').is_file()"
COPY kraken/server.py /app/server.py
ARG UID=1000
ARG GID=1000
RUN groupadd -o -g ${GID} svc && useradd -o -u ${UID} -g ${GID} -M -s /usr/sbin/nologin svc
USER ${UID}:${GID}
ENTRYPOINT ["python", "-I", "/app/server.py"]
CMD ["8000"]
