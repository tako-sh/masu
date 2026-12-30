FROM python:3.13-slim-bookworm
WORKDIR /app
COPY . .
RUN test ! -e ignored.txt && python -m venv /opt/venv && /opt/venv/bin/python -m compileall -q server.py
ENV PYTHONUNBUFFERED=1
USER 1000:1000
EXPOSE 8080
CMD ["/opt/venv/bin/python", "server.py"]
