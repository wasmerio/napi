cmake_minimum_required(VERSION 3.20)
project(napi_quickjs LANGUAGES C CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

include("${CMAKE_CURRENT_SOURCE_DIR}/../lib/cmake/NapiLifetimeOptions.cmake")

xoption(NAPI_QUICKJS_BUILD_TESTS "Build napi-quickjs tier1 tests" ON)
napi_define_lifetime_options("QuickJS")

set(NAPI_QUICKJS_ROOT "${CMAKE_CURRENT_SOURCE_DIR}")

# include("${NAPI_V8_ROOT}/cmake/NapiBuildCache.cmake")
# napi_enable_sccache_if_available()
# include("${NAPI_V8_ROOT}/cmake/NapiEngine.cmake")
# include("${NAPI_V8_ROOT}/cmake/NapiV8Resolver.cmake")
# napi_engine_set_layout("${NAPI_V8_ROOT}")
# napi_v8_resolve_configuration()

include("${NAPI_QUICKJS_ROOT}/cmake/NapiEngine.cmake")
napi_engine_set_layout("${NAPI_QUICKJS_ROOT}")

set(NAPI_QUICKJS_NODE_ROOT_DEFAULT "${NAPI_QUICKJS_ROOT}/deps/quickjs")
set(NAPI_QUICKJS_INCLUDE_DIR
  "${NAPI_QUICKJS_NODE_ROOT_DEFAULT}"
  CACHE PATH "Path to QuickJS headers"
)
set(NAPI_QUICKJS_LIBRARY_DEFAULT "${PROJECT_ROOT}/build-quickjs-napi/quickjs/libqjs.a")
set(NAPI_QUICKJS_LIBRARY
  "${NAPI_QUICKJS_LIBRARY_DEFAULT}"
  CACHE FILEPATH "Path to QuickJS static library for standalone builds"
)

message(STATUS "Resolved QuickJS include dir: ${NAPI_QUICKJS_INCLUDE_DIR}")
if(NOT TARGET qjs)
  message(STATUS "Resolved QuickJS library: ${NAPI_QUICKJS_LIBRARY}")
endif()

file(GLOB_RECURSE NAPI_QUICKJS_SRC_FILES
  "${NAPI_QUICKJS_ROOT}/src/*.h"
  "${NAPI_QUICKJS_ROOT}/src/*.cc"
  "${NAPI_QUICKJS_ROOT}/src/*.c"
)

# foreach(NAPI_V8_SRC_FILE IN LISTS NAPI_V8_SRC_FILES)
#   file(READ "${NAPI_V8_SRC_FILE}" NAPI_V8_SRC_CONTENTS)
#   if(NAPI_V8_SRC_CONTENTS MATCHES "#include <uv\\.h>" OR
#      NAPI_V8_SRC_CONTENTS MATCHES "#include \"uv\\.h\"")
#     message(FATAL_ERROR
#       "libuv usage is forbidden in napi/v8/src. "
#       "Found in: ${NAPI_V8_SRC_FILE}")
#   endif()
# endforeach()

add_library(napi_quickjs STATIC
  ../lib/src/napi_buffer_lease.cc
  ../lib/src/napi_compat.cc
  ../lib/src/napi_error_state.cc
  ../lib/src/napi_lifetime_tracker.cc
  ../lib/src/napi_periodic_gate.cc
  ../lib/src/napi_text.cc
  ../lib/src/napi_typedarray_metadata.cc
  src/js_native_api_quickjs.cc
  src/internal/napi_agent.cc
  src/internal/napi_callback_info.cc
  src/internal/napi_buffer.cc
  src/internal/napi_callsite.cc
  src/internal/napi_contextify.cc
  src/internal/napi_deferred.cc
  src/internal/napi_env.cc
  src/internal/napi_env_cleanup_hook.cc
  src/internal/napi_external.cc
  src/internal/napi_external_backing_store_hint.cc
  src/internal/napi_function.cc
  src/internal/napi_lazy_properties.cc
  src/internal/napi_module_wrap.cc
  src/internal/napi_promises.cc
  src/internal/napi_ref.cc
  src/internal/napi_scope.cc
  src/internal/napi_serdes.cc
  src/internal/napi_set_property.cc
  src/internal/napi_shared_array_buffer.cc
  src/internal/napi_util.cc
  src/internal/napi_value.cc
  src/internal/napi_webassembly_engine.cc
  src/internal/napi_webassembly_message.cc
  src/unofficial_napi.cc
)
if(NAPI_ENABLE_LIFETIME_TRACKER)
  target_sources(napi_quickjs PRIVATE src/internal/napi_lifetime_tracker.cc)
endif()

# Deprecated: napi's node_api.h Buffer, env cleanup hook and fatal calls.
# An embedder that defines them itself (Edge.js) turns this off; see
# docs/node-api.md.
option(NAPI_PROVIDE_NODE_API
  "Define node_api.h's Buffer, env cleanup hook and fatal calls (deprecated)" ON)
if(NAPI_PROVIDE_NODE_API)
  target_sources(napi_quickjs PRIVATE src/node_api_quickjs.cc)
else()
  # napi's own tests still call them; they link this, an embedder's binary
  # links its own definitions instead.
  add_library(napi_quickjs_node_api STATIC src/node_api_quickjs.cc)
  target_link_libraries(napi_quickjs_node_api PUBLIC napi_quickjs)
  target_include_directories(napi_quickjs_node_api PRIVATE "${NAPI_QUICKJS_ROOT}/src")
endif()

target_include_directories(napi_quickjs
  PUBLIC
    "${NAPI_INCLUDE_ROOT}"
    "${NAPI_ROOT}/lib/src"
    "${NAPI_QUICKJS_ROOT}/src"
  PRIVATE
    "${NAPI_QUICKJS_INCLUDE_DIR}"
)

target_compile_definitions(napi_quickjs
  PUBLIC
    NAPI_EXTERN=
    NAPI_BUNDLED_QUICKJS=1
  PRIVATE
    NAPI_QUICKJS_ENABLE_TRACE_DIAGNOSTICS=$<IF:$<CONFIG:Debug>,1,0>
    $<$<BOOL:${NAPI_ENABLE_LIFETIME_TRACKER}>:NAPI_ENABLE_LIFETIME_TRACKER=1>
    $<$<BOOL:${NAPI_ENABLE_LIFETIME_PERIODIC_STATS}>:NAPI_ENABLE_LIFETIME_PERIODIC_STATS=1>
    $<$<BOOL:${NAPI_ENABLE_LIFETIME_TAG_STATS}>:NAPI_ENABLE_LIFETIME_TAG_STATS=1>
    $<$<BOOL:${NAPI_ENABLE_LIFETIME_STRING_SYMBOL_DUMP}>:NAPI_ENABLE_LIFETIME_STRING_SYMBOL_DUMP=1>
)
if(CMAKE_CXX_COMPILER_ID MATCHES "Clang|GNU")
  target_compile_options(napi_quickjs PRIVATE -fno-rtti)
endif()
if(NAPI_QUICKJS_DEFINES)
  target_compile_definitions(napi_quickjs PRIVATE ${NAPI_QUICKJS_DEFINES})
endif()
if(TARGET qjs)
  target_link_libraries(napi_quickjs PUBLIC qjs)
elseif(NAPI_QUICKJS_LIBRARY)
  target_link_libraries(napi_quickjs PUBLIC "${NAPI_QUICKJS_LIBRARY}")
endif()
# QuickJS has no WebAssembly. Set this to a target that provides a Wasm C API
# (wasm.h and its library, with Wasmer's shared memory extensions) to build
# napi's WebAssembly (lib/src/webassembly), which every env then has, as with
# V8. A WASIX build imports the C API from its host (napi's runner serves it),
# so the target need only provide wasm.h there.
set(NAPI_WEBASSEMBLY_C_API_TARGET "" CACHE STRING
  "Target providing the Wasm C API for napi's WebAssembly; empty for none")
if(NAPI_WEBASSEMBLY_C_API_TARGET)
  target_sources(napi_quickjs PRIVATE ../lib/src/webassembly/napi_webassembly.cc)
  target_link_libraries(napi_quickjs PUBLIC ${NAPI_WEBASSEMBLY_C_API_TARGET})
  target_compile_definitions(napi_quickjs PRIVATE NAPI_WEBASSEMBLY=1)
endif()
if(NAPI_QUICKJS_EXTRA_LIBS)
  target_link_libraries(napi_quickjs PUBLIC ${NAPI_QUICKJS_EXTRA_LIBS})
endif()
if(NAPI_QUICKJS_BUILD_TESTS)
  enable_testing()
  set(NAPI_TEST_ENGINE quickjs)
  add_subdirectory("${NAPI_TESTS_ROOT}" "${CMAKE_CURRENT_BINARY_DIR}/tests")
endif()
