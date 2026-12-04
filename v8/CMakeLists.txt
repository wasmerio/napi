cmake_minimum_required(VERSION 3.20)
project(napi_v8 LANGUAGES C CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)

include("${CMAKE_CURRENT_SOURCE_DIR}/../lib/cmake/NapiLifetimeOptions.cmake")

xoption(NAPI_V8_BUILD_TESTS "Build napi-v8 tier1 tests" ON)
napi_define_lifetime_options("V8")

set(NAPI_V8_ROOT "${CMAKE_CURRENT_SOURCE_DIR}")
include("${NAPI_V8_ROOT}/cmake/NapiBuildCache.cmake")
napi_enable_sccache_if_available()
include("${NAPI_V8_ROOT}/cmake/NapiEngine.cmake")
include("${NAPI_V8_ROOT}/cmake/NapiV8Resolver.cmake")
napi_engine_set_layout("${NAPI_V8_ROOT}")
napi_v8_resolve_configuration()

file(GLOB_RECURSE NAPI_V8_SRC_FILES
  "${NAPI_V8_ROOT}/src/*.h"
  "${NAPI_V8_ROOT}/src/*.cc"
  "${NAPI_V8_ROOT}/src/*.c"
)
foreach(NAPI_V8_SRC_FILE IN LISTS NAPI_V8_SRC_FILES)
  file(READ "${NAPI_V8_SRC_FILE}" NAPI_V8_SRC_CONTENTS)
  if(NAPI_V8_SRC_CONTENTS MATCHES "#include <uv\\.h>" OR
     NAPI_V8_SRC_CONTENTS MATCHES "#include \"uv\\.h\"")
    message(FATAL_ERROR
      "libuv usage is forbidden in napi/v8/src. "
      "Found in: ${NAPI_V8_SRC_FILE}")
  endif()
endforeach()

add_library(napi_v8 STATIC
  ../lib/src/napi_buffer_lease.cc
  ../lib/src/napi_compat.cc
  ../lib/src/napi_error_state.cc
  ../lib/src/napi_lifetime_tracker.cc
  ../lib/src/napi_periodic_gate.cc
  ../lib/src/napi_text.cc
  ../lib/src/napi_typedarray_metadata.cc
  src/js_native_api_v8.cc
  src/internal/napi_escapable_handle_scope_wrapper.cc
  src/internal/napi_external_wrapper.cc
  src/internal/napi_function_callback_info.cc
  src/internal/napi_getter_callback_info.cc
  src/internal/napi_handle_scope_wrapper.cc
  src/internal/napi_lifetime_tracker.cc
  src/internal/napi_ref.cc
  src/internal/napi_ref_tracker.cc
  src/internal/napi_ref_with_data.cc
  src/internal/napi_ref_with_finalizer.cc
  src/internal/napi_setter_callback_info.cc
  src/unofficial_napi.cc
  src/unofficial_napi_error_utils.cc
  src/unofficial_napi_contextify.cc
  src/edge_v8_platform.cc
)

# Deprecated: napi's node_api.h Buffer, env cleanup hook and fatal calls.
# An embedder that defines them itself (Edge.js) turns this off; see
# docs/node-api.md.
option(NAPI_PROVIDE_NODE_API
  "Define node_api.h's Buffer, env cleanup hook and fatal calls (deprecated)" ON)
if(NAPI_PROVIDE_NODE_API)
  target_sources(napi_v8 PRIVATE src/node_api_v8.cc)
else()
  # napi's own tests still call them; they link this, an embedder's binary
  # links its own definitions instead.
  add_library(napi_v8_node_api STATIC src/node_api_v8.cc)
  target_link_libraries(napi_v8_node_api PUBLIC napi_v8)
  target_include_directories(napi_v8_node_api PRIVATE "${NAPI_V8_ROOT}/src")
endif()

target_include_directories(napi_v8
  PUBLIC
    "${NAPI_INCLUDE_ROOT}"
    "${NAPI_ROOT}/lib/src"
  PRIVATE
    "${NAPI_V8_ROOT}/src"
    "${NAPI_V8_INCLUDE_DIR}"
)

target_compile_definitions(napi_v8
  PUBLIC
    NAPI_EXTERN=
    EDGE_BUNDLED_NAPI_V8=1
  PRIVATE
    $<$<BOOL:${NAPI_ENABLE_LIFETIME_TRACKER}>:NAPI_ENABLE_LIFETIME_TRACKER=1>
    $<$<BOOL:${NAPI_ENABLE_LIFETIME_PERIODIC_STATS}>:NAPI_ENABLE_LIFETIME_PERIODIC_STATS=1>
    $<$<BOOL:${NAPI_ENABLE_LIFETIME_TAG_STATS}>:NAPI_ENABLE_LIFETIME_TAG_STATS=1>
    $<$<BOOL:${NAPI_ENABLE_LIFETIME_STRING_SYMBOL_DUMP}>:NAPI_ENABLE_LIFETIME_STRING_SYMBOL_DUMP=1>
)
if(CMAKE_CXX_COMPILER_ID MATCHES "Clang|GNU")
  target_compile_options(napi_v8 PRIVATE -fno-rtti)
endif()
if(NAPI_V8_DEFINES)
  target_compile_definitions(napi_v8 PRIVATE ${NAPI_V8_DEFINES})
endif()
# ICU's C API in the V8 library carries V8's ICU major version as a suffix
# (ucal_setDefaultTimeZone_74), and no ICU headers ship with a prebuilt V8:
# unofficial_napi.cc declares the prototypes with the suffix found here, as
# build.rs does. 0 (no nm, or the library defines none) builds the time zone
# and locale overrides as napi_generic_failure.
set(_napi_icu_suffix 0)
if(CMAKE_NM AND EXISTS "${NAPI_V8_LIBRARY}")
  execute_process(
    COMMAND "${CMAKE_NM}" -g "${NAPI_V8_LIBRARY}"
    OUTPUT_VARIABLE _napi_v8_symbols
    ERROR_QUIET
  )
  # All digits up to the end of the line, as build.rs takes them: not the 74
  # of ucal_setDefaultTimeZone_74_<suffix> (ICU built with a library suffix).
  string(APPEND _napi_v8_symbols "\n")
  if(_napi_v8_symbols MATCHES "[ \t]T _?ucal_setDefaultTimeZone_([0-9]+)[\r\n]")
    set(_napi_icu_suffix "${CMAKE_MATCH_1}")
  endif()
  unset(_napi_v8_symbols)
endif()
if(_napi_icu_suffix STREQUAL "0")
  message(WARNING
    "${NAPI_V8_LIBRARY} defines no ucal_setDefaultTimeZone_<version>: "
    "building without the ICU time zone and locale overrides")
endif()
target_compile_definitions(napi_v8 PRIVATE NAPI_ICU_SUFFIX=${_napi_icu_suffix})
# Also for test_71, which sets ICU's default locale itself.
set_target_properties(napi_v8 PROPERTIES NAPI_ICU_SUFFIX "${_napi_icu_suffix}")
if(NAPI_V8_LIBRARY)
  target_link_libraries(napi_v8 PUBLIC "${NAPI_V8_LIBRARY}")
endif()
if(NAPI_V8_EXTRA_LIBS)
  target_link_libraries(napi_v8 PUBLIC ${NAPI_V8_EXTRA_LIBS})
endif()
if(NAPI_V8_BUILD_TESTS)
  enable_testing()
  set(NAPI_TEST_ENGINE v8)
  add_subdirectory("${NAPI_TESTS_ROOT}" "${CMAKE_CURRENT_BINARY_DIR}/tests")
endif()
