FROM rust:1-alpine AS build
RUN apk add --no-cache build-base cmake perl
WORKDIR /src
COPY . .
RUN cargo build --release --locked

FROM alpine:3
RUN apk add --no-cache ca-certificates git
COPY --from=build /src/target/release/datalensctl /usr/local/bin/datalensctl
WORKDIR /work
CMD ["datalensctl", "--help"]
