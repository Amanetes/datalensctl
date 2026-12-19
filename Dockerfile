# cargo-chef собирает зависимости отдельным слоем: он пересобирается только при изменении
# Cargo.toml или Cargo.lock, а не при каждой правке кода.
FROM rust:1-alpine AS chef
RUN apk add --no-cache build-base cmake perl && cargo install cargo-chef --locked
WORKDIR /src

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

FROM chef AS build
COPY --from=planner /src/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json
COPY . .
RUN cargo build --release --locked

FROM alpine:3
RUN apk add --no-cache ca-certificates git
COPY --from=build /src/target/release/datalensctl /usr/local/bin/datalensctl
WORKDIR /work
CMD ["datalensctl", "--help"]
