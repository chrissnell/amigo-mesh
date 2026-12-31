cmake_minimum_required(VERSION 3.22)

# Only the bootloader is used. The application exists because ESP-IDF needs one.
set(COMPONENTS main)
include($ENV{IDF_PATH}/tools/cmake/project.cmake)
project(amigo-bootloader)
