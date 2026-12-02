# The postgres image with the research extension built against its own headers.
ARG MAJOR=19
FROM postgres:${MAJOR}
ARG MAJOR
RUN apt-get update && apt-get install -y --no-install-recommends build-essential "postgresql-server-dev-${MAJOR}" \
 && rm -rf /var/lib/apt/lists/*
COPY . /src
RUN make -C /src && make -C /src install
