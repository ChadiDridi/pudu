FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev gcc make
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
COPY ui ui
COPY assets assets
RUN cargo build --release --locked && mkdir /empty \
  && printf 'listen = "0.0.0.0:9200"\ndata = "/data"\n\n[auth]\n# The container decides who can connect: publish the port on 127.0.0.1, or add users.\nallow_anonymous = true\n' >/pudu.toml

FROM scratch
COPY --from=build /src/target/release/pudu /pudu
COPY --from=build /pudu.toml /etc/pudu/pudu.toml
COPY --from=build --chown=1000:1000 /empty /data
USER 1000:1000
VOLUME /data
EXPOSE 9200
ENTRYPOINT ["/pudu"]
CMD ["--config", "/etc/pudu/pudu.toml"]
