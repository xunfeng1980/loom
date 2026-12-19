cmake_minimum_required(VERSION 3.16)
project(loom_spark_jni LANGUAGES C)

set(JAVA_HOME "" CACHE PATH "Java 17 home used for JNI headers")
if(NOT JAVA_HOME AND DEFINED ENV{JAVA_HOME})
    set(JAVA_HOME "$ENV{JAVA_HOME}")
endif()

find_program(LOOM_JAVAC_EXECUTABLE
    NAMES javac
    HINTS "${JAVA_HOME}/bin"
    NO_DEFAULT_PATH)
if(NOT LOOM_JAVAC_EXECUTABLE)
    message(FATAL_ERROR "javac was not found under JAVA_HOME=${JAVA_HOME}")
endif()
execute_process(
    COMMAND "${LOOM_JAVAC_EXECUTABLE}" -version
    OUTPUT_VARIABLE LOOM_JAVAC_VERSION
    ERROR_VARIABLE LOOM_JAVAC_VERSION
    OUTPUT_STRIP_TRAILING_WHITESPACE
    ERROR_STRIP_TRAILING_WHITESPACE)
if(NOT LOOM_JAVAC_VERSION MATCHES "^javac 17\\.")
    message(FATAL_ERROR "Java 17 is required; ${LOOM_JAVAC_EXECUTABLE} reports ${LOOM_JAVAC_VERSION}")
endif()

find_path(LOOM_JNI_INCLUDE_DIR
    NAMES jni.h
    HINTS "${JAVA_HOME}/include"
    NO_DEFAULT_PATH)
if(APPLE)
    set(LOOM_JNI_PLATFORM darwin)
elseif(UNIX)
    set(LOOM_JNI_PLATFORM linux)
else()
    message(FATAL_ERROR "Unsupported JNI host platform")
endif()
find_path(LOOM_JNI_PLATFORM_INCLUDE_DIR
    NAMES jni_md.h
    HINTS "${LOOM_JNI_INCLUDE_DIR}/${LOOM_JNI_PLATFORM}"
    NO_DEFAULT_PATH)
if(NOT LOOM_JNI_INCLUDE_DIR OR NOT LOOM_JNI_PLATFORM_INCLUDE_DIR)
    message(FATAL_ERROR "JNI headers were not found under JAVA_HOME=${JAVA_HOME}")
endif()

set(LOOM_FFI_LIBRARY "" CACHE FILEPATH "Path to Cargo's libloom_ffi dynamic library")
if(NOT LOOM_FFI_LIBRARY)
    message(FATAL_ERROR "Set LOOM_FFI_LIBRARY to the Cargo libloom_ffi dynamic library")
endif()
get_filename_component(LOOM_FFI_LIBRARY "${LOOM_FFI_LIBRARY}" ABSOLUTE)
if(NOT EXISTS "${LOOM_FFI_LIBRARY}")
    message(FATAL_ERROR "LOOM_FFI_LIBRARY does not exist: ${LOOM_FFI_LIBRARY}")
endif()
get_filename_component(LOOM_FFI_LIBRARY_DIR "${LOOM_FFI_LIBRARY}" DIRECTORY)

add_library(loom_ffi SHARED IMPORTED)
set_target_properties(loom_ffi PROPERTIES IMPORTED_LOCATION "${LOOM_FFI_LIBRARY}")

add_library(loom_spark_jni SHARED loom_spark_jni.c)
target_include_directories(loom_spark_jni PRIVATE
    "${CMAKE_CURRENT_SOURCE_DIR}"
    "${LOOM_JNI_INCLUDE_DIR}"
    "${LOOM_JNI_PLATFORM_INCLUDE_DIR}")
target_link_libraries(loom_spark_jni PRIVATE loom_ffi)
set_target_properties(loom_spark_jni PROPERTIES
    C_STANDARD 11
    C_STANDARD_REQUIRED YES
    C_EXTENSIONS NO
    LIBRARY_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}"
    RUNTIME_OUTPUT_DIRECTORY "${CMAKE_BINARY_DIR}")
if(CMAKE_C_COMPILER_ID MATCHES "AppleClang|Clang|GNU")
    target_compile_options(loom_spark_jni PRIVATE -Wall -Wextra -Wpedantic)
endif()
if(APPLE)
    set_target_properties(loom_spark_jni PROPERTIES
        BUILD_RPATH "${LOOM_FFI_LIBRARY_DIR}"
        INSTALL_RPATH "@loader_path;${LOOM_FFI_LIBRARY_DIR}")
else()
    set_target_properties(loom_spark_jni PROPERTIES
        BUILD_RPATH "${LOOM_FFI_LIBRARY_DIR}"
        INSTALL_RPATH "\$ORIGIN;${LOOM_FFI_LIBRARY_DIR}")
endif()
