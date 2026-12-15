#!/usr/bin/env bash
# Run from repository root on Ubuntu 24.04 x86_64. Outputs one executable.
set -euo pipefail
rev=180d5a8fecd2f69b93229c467440385577e9eb98
out="$PWD/target/suite/pisa"
mkdir -p "$out"
sudo apt-get -qq update
sudo apt-get -qq install -y build-essential cmake ninja-build autoconf automake libtool pkg-config \
    libboost-dev libtbb-dev zlib1g-dev
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
src=$work/pisa
git init --quiet "$src"
git -C "$src" remote add origin https://github.com/pisa-engine/pisa.git
git -C "$src" fetch --quiet --depth 1 origin "$rev"
git -C "$src" checkout --quiet --detach FETCH_HEAD
test "$(git -C "$src" rev-parse HEAD)" = "$rev"
git -C "$src" submodule update --init --recursive --depth 1 --jobs 6
# Compile on one runner, execute on another. Keep PISA's optimized code
# while avoiding host-specific AVX-512 requirements on the destination.
find "$src" -name CMakeLists.txt -exec sed -i 's/-march=native/-march=x86-64-v3/g' {} +
cp benchmarks/suite/pisa/bridge.cpp "$src/sift_pisa.cpp"
cat >> "$src/CMakeLists.txt" <<'CMAKE'

add_executable(sift_pisa sift_pisa.cpp)
target_link_libraries(sift_pisa PRIVATE pisa)
CMAKE
cmake -G Ninja -S "$src" -B "$work/build" \
    -DPISA_CI_BUILD=ON -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_POLICY_VERSION_MINIMUM=3.5 \
    -DPISA_SYSTEM_BOOST=ON -DPISA_SYSTEM_ONETBB=ON \
    -DPISA_BUILD_TOOLS=OFF -DPISA_ENABLE_ICU=OFF \
    -DPISA_ENABLE_TESTING=OFF -DPISA_ENABLE_BENCHMARKING=OFF -DBUILD_TESTING=OFF
cmake --build "$work/build" --parallel "${PISA_JOBS:-3}" --target sift_pisa
install -s -m755 "$work/build/bin/sift_pisa" "$out/sift_pisa"
ldd "$out/sift_pisa"
python3 -I benchmarks/suite/pisa.py
