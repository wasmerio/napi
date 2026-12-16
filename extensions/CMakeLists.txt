option(NAPI_BUILD_TEMPORAL "Build the engine-independent Temporal extension" OFF)
option(NAPI_BUILD_WEBASSEMBLY "Build the WebAssembly extension for engines without WebAssembly" OFF)

option(NAPI_INSTALL_TEMPORAL "Install Temporal in new V8 and QuickJS realms" OFF)
option(NAPI_INSTALL_WEBASSEMBLY "Install WebAssembly in new QuickJS realms" OFF)

if(NAPI_BUILD_TEMPORAL OR NAPI_INSTALL_TEMPORAL)
  add_subdirectory(temporal)
endif()
if(NAPI_BUILD_WEBASSEMBLY OR NAPI_INSTALL_WEBASSEMBLY)
  add_subdirectory(webassembly)
endif()
