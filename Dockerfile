FROM rust:alpine AS build
RUN apk add --no-cache build-base perl cmake
WORKDIR /src
COPY . .
RUN RUSTFLAGS="-C target-cpu=x86-64-v2" cargo build --release --locked

FROM alpine
RUN apk add --no-cache chromium ca-certificates
COPY --from=build /src/target/release/sift /usr/local/bin/sift
VOLUME /data
EXPOSE 8787
ENTRYPOINT ["sift", "--dir", "/data"]
CMD ["--bind", "0.0.0.0:8787"]
