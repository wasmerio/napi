# One archive shared by the V8 and QuickJS providers.
find_program(NAPI_TEMPORAL_CARGO cargo REQUIRED)
set(_cargo_target "${CMAKE_CURRENT_BINARY_DIR}/target")
set(_archive "${_cargo_target}/release/${CMAKE_STATIC_LIBRARY_PREFIX}napi_temporal${CMAKE_STATIC_LIBRARY_SUFFIX}")
add_custom_command(
  OUTPUT "${_archive}"
  COMMAND "${CMAKE_COMMAND}" -E env "CXX=${CMAKE_CXX_COMPILER}"
          "${NAPI_TEMPORAL_CARGO}" build --release --locked --target-dir "${_cargo_target}"
  WORKING_DIRECTORY "${CMAKE_CURRENT_SOURCE_DIR}"
  DEPENDS Cargo.toml Cargo.lock build.rs src/lib.rs
          src/bindings.cc src/napi.hpp src/convert.hpp src/methods.hpp
          "${NAPI_ROOT}/include/napi_temporal.h" "${NAPI_ROOT}/include/unofficial_napi.h"
          "${NAPI_ROOT}/include/js_native_api.h" "${NAPI_ROOT}/include/js_native_api_types.h"
  VERBATIM
)
add_custom_target(napi_temporal_build ALL DEPENDS "${_archive}")
add_library(napi_temporal STATIC IMPORTED GLOBAL)
add_dependencies(napi_temporal napi_temporal_build)
set_target_properties(napi_temporal PROPERTIES IMPORTED_LOCATION "${_archive}"
                      IMPORTED_LINK_INTERFACE_LANGUAGES CXX)
target_include_directories(napi_temporal INTERFACE "${NAPI_ROOT}/include")
if(APPLE)
  target_link_libraries(napi_temporal INTERFACE "-framework CoreFoundation")
elseif(UNIX)
  target_link_libraries(napi_temporal INTERFACE pthread ${CMAKE_DL_LIBS} m)
endif()
