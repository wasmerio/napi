if(NOT TARGET temporal_capi)
  include("${NAPI_ROOT}/cmake/TemporalCapi.cmake")
endif()

# An enabled provider includes the objects in its own archive. This keeps
# references from the bindings back to N-API resolvable on single-pass linkers.
add_library(napi_temporal_objects OBJECT src/bindings.cc)
target_compile_features(napi_temporal_objects PRIVATE cxx_std_20)
target_compile_definitions(napi_temporal_objects PRIVATE NAPI_EXTERN= NAPI_EXTENSION_WASMER_EXTERN=)
target_include_directories(napi_temporal_objects
  PUBLIC "${NAPI_ROOT}/include"
  PRIVATE "${NAPI_ROOT}/lib/src")
target_link_libraries(napi_temporal_objects PRIVATE temporal_capi)

add_library(napi_temporal STATIC)
target_link_libraries(napi_temporal PUBLIC napi_temporal_objects)
