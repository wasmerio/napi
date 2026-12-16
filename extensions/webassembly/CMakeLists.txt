# A separate archive so a host can link it with a Node-API provider whose
# engine has no WebAssembly (QuickJS). It needs a Wasm C API: wasm.h and its
# library, with Wasmer's shared memory extensions. A WASIX build imports the
# C API from its host (napi's runner serves it), so there the target need
# only provide wasm.h.
set(NAPI_WEBASSEMBLY_C_API_TARGET "" CACHE STRING
  "Target providing the Wasm C API for the WebAssembly extension")
if(NOT NAPI_WEBASSEMBLY_C_API_TARGET)
  message(FATAL_ERROR
    "NAPI_BUILD_WEBASSEMBLY needs NAPI_WEBASSEMBLY_C_API_TARGET, a target that provides wasm.h")
endif()

get_filename_component(_napi_webassembly_root "${CMAKE_CURRENT_SOURCE_DIR}/../.." ABSOLUTE)
# An enabled provider includes the objects in its own archive. This keeps
# references from the bindings back to N-API resolvable on single-pass linkers.
add_library(napi_webassembly_objects OBJECT src/napi_webassembly.cc)
target_compile_features(napi_webassembly_objects PRIVATE cxx_std_17)
target_include_directories(napi_webassembly_objects
  PUBLIC "${_napi_webassembly_root}/include"
  PRIVATE "${_napi_webassembly_root}/lib/src")
# The provider defines napi_* and napi_extension::* in the same
# link, as it does for any addon linked into the host.
target_compile_definitions(napi_webassembly_objects PRIVATE NAPI_EXTERN=)
target_link_libraries(napi_webassembly_objects PUBLIC ${NAPI_WEBASSEMBLY_C_API_TARGET})

add_library(napi_webassembly STATIC)
target_link_libraries(napi_webassembly PUBLIC napi_webassembly_objects)
