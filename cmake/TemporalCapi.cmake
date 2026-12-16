# Build the published C API with its own lockfile and matching C++ headers.
include(FetchContent)
find_program(NAPI_TEMPORAL_CARGO cargo REQUIRED)
if(POLICY CMP0135)
  cmake_policy(SET CMP0135 NEW)
endif()
FetchContent_Declare(temporal_capi
  URL https://static.crates.io/crates/temporal_capi/temporal_capi-0.2.6.crate
  URL_HASH SHA256=f48eb9ca4ca22caaa48d1e7a534ad3fd598a23d1a71945e8ad5ac0be501fa5f2
  DOWNLOAD_NAME temporal_capi-0.2.6.tar.gz)
FetchContent_MakeAvailable(temporal_capi)

# Keep Cargo from discovering a parent Wasmer workspace in an in-tree build.
file(READ "${temporal_capi_SOURCE_DIR}/Cargo.toml" manifest)
file(CONFIGURE OUTPUT "${temporal_capi_BINARY_DIR}/Cargo.toml" CONTENT "@manifest@\n[workspace]\n" @ONLY)
configure_file("${temporal_capi_SOURCE_DIR}/Cargo.lock" "${temporal_capi_BINARY_DIR}/Cargo.lock" COPYONLY)
file(COPY "${temporal_capi_SOURCE_DIR}/src" DESTINATION "${temporal_capi_BINARY_DIR}")

set(target_dir "${CMAKE_CURRENT_BINARY_DIR}/cargo")
set(archive "${target_dir}/release/${CMAKE_STATIC_LIBRARY_PREFIX}temporal_capi${CMAKE_STATIC_LIBRARY_SUFFIX}")
add_custom_command(OUTPUT "${archive}"
  COMMAND "${NAPI_TEMPORAL_CARGO}" rustc --locked --release --lib --crate-type=staticlib
          --features compiled_data,temporal_rs/float64_representable_durations
          --target-dir "${target_dir}"
  WORKING_DIRECTORY "${temporal_capi_BINARY_DIR}"
  DEPENDS "${CMAKE_CURRENT_LIST_FILE}" "${temporal_capi_BINARY_DIR}/Cargo.toml" "${temporal_capi_BINARY_DIR}/Cargo.lock"
  VERBATIM)
add_custom_target(build_temporal_capi DEPENDS "${archive}")
add_library(temporal_capi STATIC IMPORTED GLOBAL)
add_dependencies(temporal_capi build_temporal_capi)
set_target_properties(temporal_capi PROPERTIES IMPORTED_LOCATION "${archive}")
target_include_directories(temporal_capi INTERFACE "${temporal_capi_SOURCE_DIR}/bindings/cpp")
if(UNIX AND NOT APPLE)
  target_link_libraries(temporal_capi INTERFACE pthread ${CMAKE_DL_LIBS} m)
endif()
