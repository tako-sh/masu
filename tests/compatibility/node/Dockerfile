FROM node:22-alpine
WORKDIR /app
COPY package.json package-lock.json ./
COPY greeting/ ./greeting/
RUN --mount=type=cache,target=/root/.npm npm ci --offline --omit=dev --ignore-scripts --no-audit --no-fund
COPY --chown=node:node server.js .
USER node
EXPOSE 8080
CMD ["node", "server.js"]
