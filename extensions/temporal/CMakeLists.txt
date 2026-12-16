if(NOT TARGET temporal_capi)
  include("${NAPI_ROOT}/cmake/TemporalCapi.cmake")
endif()

add_library(napi_temporal STATIC src/bindings.cc)
target_compile_features(napi_temporal PRIVATE cxx_std_20)
target_compile_definitions(napi_temporal PRIVATE NAPI_EXTERN= NAPI_EXTENSION_WASMER_EXTERN=)
target_include_directories(napi_temporal
  PUBLIC "${NAPI_ROOT}/include"
  PRIVATE "${NAPI_ROOT}/lib/src")
target_link_libraries(napi_temporal PRIVATE temporal_capi)
