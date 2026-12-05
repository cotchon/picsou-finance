# Base: services/base, target `chromium`. The bank's own login page runs in the browser so that
# its script builds the sign-in request.
ARG SIDECAR_BASE=picsou-sidecar-chromium
FROM ${SIDECAR_BASE}

WORKDIR /app

RUN groupadd -r sg && useradd -r -g sg -m -d /home/sg sg \
    && chown -R sg:sg /app
USER sg

COPY --chown=sg:sg main.py bank.py client.py snapshot.py accounts_parser.py legacy_pages.py virtual_pad.py ./

EXPOSE 8001
CMD ["uvicorn", "main:app", "--host", "0.0.0.0", "--port", "8001"]
