# E010's image (PostgreSQL 19 with the research extension and its build tools) plus the output plugin
# auditstream_decoder, built against the same headers.
FROM auditstream-research-native:19-e010
COPY . /src-decoder
RUN make -C /src-decoder && make -C /src-decoder install
