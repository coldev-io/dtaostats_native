FROM node:24.21.0-bookworm-slim
WORKDIR /app
COPY package.json package-lock.json ./
RUN npm ci --ignore-scripts --omit=dev --no-audit --no-fund && mkdir output cache && chown node:node output cache
COPY src ./src
USER node
ENTRYPOINT ["node", "src/main.mjs"]
CMD ["--blocks", "360"]
