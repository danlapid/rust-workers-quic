#!/usr/bin/env bash
# Shared Emscripten + wasm-bindgen + Node + libclang discovery helpers,
# reusing the Emscripten SDK and wasm-bindgen CLI cached by `worker-build`.

worker_build_cache_root() {
  if [ "$(uname -s)" = "Darwin" ]; then
    echo "$HOME/Library/Caches/worker-build"
  else
    echo "${XDG_CACHE_HOME:-$HOME/.cache}/worker-build"
  fi
}

find_worker_build_emsdk() {
  if [ -n "${EMSDK:-}" ] && [ -x "$EMSDK/upstream/emscripten/emcc" ]; then
    echo "$EMSDK"
    return 0
  fi
  local cache_root cfg ver found
  cache_root="$(worker_build_cache_root)"
  cfg="$(ls -t "$cache_root"/emscripten-*.config 2>/dev/null | head -n 1 || true)"
  if [ -n "$cfg" ]; then
    ver="$(basename "$cfg" .config | sed 's/^emscripten-//')"
    if [ -x "$cache_root/emsdk-$ver/upstream/emscripten/emcc" ]; then
      echo "$cache_root/emsdk-$ver"
      return 0
    fi
  fi
  found="$(ls -d "$cache_root"/emsdk-* 2>/dev/null | sort -V | tail -n 1 || true)"
  if [ -n "$found" ] && [ -x "$found/upstream/emscripten/emcc" ]; then
    echo "$found"
    return 0
  fi
  return 1
}

find_worker_build_bindgen_dir() {
  local cache_root found
  cache_root="$(worker_build_cache_root)"
  found="$(ls -d "$cache_root"/wasm-bindgen-* 2>/dev/null | sort -V | tail -n 1 || true)"
  if [ -n "$found" ] && [ -x "$found/wasm-bindgen" ]; then
    echo "$found"
    return 0
  fi
  if command -v wasm-bindgen >/dev/null 2>&1; then
    dirname "$(command -v wasm-bindgen)"
    return 0
  fi
  return 1
}

find_node_24_plus() {
  local emsdk_dir="$1"
  if [ -n "${NODE:-}" ] && [ -x "$NODE" ]; then
    echo "$NODE"
    return 0
  fi
  local sys_node major
  sys_node="$(command -v node || true)"
  if [ -n "$sys_node" ]; then
    major="$("$sys_node" -p 'process.versions.node.split(".")[0]' 2>/dev/null || echo 0)"
    if [ "$major" -ge 24 ]; then
      echo "$sys_node"
      return 0
    fi
  fi
  local bundled
  bundled="$(ls -d "$emsdk_dir"/node/*/bin/node 2>/dev/null | sort -V | tail -n 1 || true)"
  if [ -n "$bundled" ] && [ -x "$bundled" ]; then
    echo "$bundled"
    return 0
  fi
  if [ -n "$sys_node" ]; then
    echo "$sys_node"
    return 0
  fi
  return 1
}

# On macOS, /bin/sh (used by Emscripten's `emcc` launcher script) can be killed
# with SIGKILL when rustc passes large EXPORTED_FUNCTIONS argument lists (>150KB).
# Build a direct Python launcher shim pointing at the real Emscripten tree.
prepare_emscripten_shim() {
  local repo="$1"
  local real_em_dir="$2"
  local shim_dir="$repo/.work/emscripten-shim"
  local py
  py="$(command -v python3)"
  rm -rf "$shim_dir"
  mkdir -p "$shim_dir"
  for entry in "$real_em_dir"/*; do
    local name
    name="$(basename "$entry")"
    case "$name" in
      emcc|em++) ;;
      *) ln -s "$entry" "$shim_dir/$name" ;;
    esac
  done
  for tool in emcc em++; do
    cat > "$shim_dir/$tool" <<EOF
#!$py -E
import os, sys
os.environ.pop("_PYTHON_SYSCONFIGDATA_NAME", None)
os.execv("$py", ["$py", "-E", "$real_em_dir/$tool.py"] + sys.argv[1:])
EOF
    chmod +x "$shim_dir/$tool"
  done
  echo "$shim_dir"
}

configure_boringssl_env() {
  local repo="$1"
  local real_em_dir="$2"
  local res=""
  if [ -z "${LIBCLANG_PATH:-}" ]; then
    if command -v brew >/dev/null 2>&1 && LLVM="$(brew --prefix llvm 2>/dev/null)" && [ -d "$LLVM/lib" ]; then
      export LIBCLANG_PATH="$LLVM/lib"
      res="$("$LLVM/bin/clang" -print-resource-dir 2>/dev/null || true)"
    else
      for d in /usr/lib/llvm-*/lib /usr/lib/x86_64-linux-gnu /usr/lib/aarch64-linux-gnu; do
        if ls "$d"/libclang.so* >/dev/null 2>&1; then
          export LIBCLANG_PATH="$d"
          break
        fi
      done
      res="$(clang -print-resource-dir 2>/dev/null || true)"
    fi
  fi
  export CMAKE_TOOLCHAIN_FILE="$repo/cmake/boringssl-emscripten.cmake"
  export BINDGEN_EXTRA_CLANG_ARGS="-target wasm32-unknown-emscripten -fvisibility=default --sysroot=$real_em_dir/cache/sysroot${res:+ -resource-dir $res -isystem $res/include} -isystem $real_em_dir/cache/sysroot/include/wasm32-emscripten -isystem $real_em_dir/cache/sysroot/include"
}
