#!/usr/bin/env bash
# Run from the repository root. Keep classes and jars out of the measured store.
set -euo pipefail
out="$PWD/target/suite/lucene"
mkdir -p "$out"
resolve() {
    local group="$1" artifact="$2" version="$3"
    mvn -B --no-transfer-progress --strict-checksums \
        org.apache.maven.plugins:maven-dependency-plugin:3.8.1:get \
        "-Dartifact=$group:$artifact:$version" -Dtransitive=false
    cp "$HOME/.m2/repository/${group//.//}/$artifact/$version/$artifact-$version.jar" \
        "$out/$artifact.jar"
}
resolve org.apache.lucene lucene-core 9.12.3
resolve org.apache.lucene lucene-analysis-common 9.12.3
sha256sum "$out/lucene-core.jar" "$out/lucene-analysis-common.jar"
javac --release 21 -encoding UTF-8 -cp "$out/*" -d "$out" benchmarks/suite/SuiteLucene.java
