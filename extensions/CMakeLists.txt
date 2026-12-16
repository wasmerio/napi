option(NAPI_BUILD_TEMPORAL "Build the engine-independent Temporal extension" OFF)
option(NAPI_BUILD_WEBASSEMBLY "Build the WebAssembly extension for engines without WebAssembly" OFF)

if(NAPI_BUILD_TEMPORAL)
  add_subdirectory(temporal)
endif()
if(NAPI_BUILD_WEBASSEMBLY)
  add_subdirectory(webassembly)
endif()
