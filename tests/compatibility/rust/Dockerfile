FROM rust:1.90-alpine AS build
WORKDIR /src
COPY main.rs .
RUN rustc --edition=2021 -O -o /server main.rs

FROM scratch
COPY --from=build /server /server
USER 65532:65532
EXPOSE 8080
ENTRYPOINT ["/server"]
