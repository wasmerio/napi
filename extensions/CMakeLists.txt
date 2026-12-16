option(NAPI_BUILD_TEMPORAL "Build the engine-independent Temporal extension" OFF)

if(NAPI_BUILD_TEMPORAL)
  add_subdirectory(temporal)
endif()
