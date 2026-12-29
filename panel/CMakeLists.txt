cmake_minimum_required(VERSION 3.21)
# The control panel (`holos-panel`) is a Cargo package; see Cargo.toml.
project(holos-parallax VERSION 0.2.0 LANGUAGES CXX)

set(CMAKE_CXX_STANDARD 20)
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_AUTOMOC ON)

find_package(Qt6 REQUIRED COMPONENTS Core Gui Qml Quick Network)
find_package(LayerShellQt QUIET)

qt_standard_project_setup(REQUIRES 6.5)

# Head-tracked 3D parallax desktop layer (`holos-parallax`)
if(LayerShellQt_FOUND)
    qt_add_executable(holos-parallax
        parallax/main.cpp
        parallax/parallax_backend.h
        parallax/parallax_backend.cpp
    )

    qt_add_qml_module(holos-parallax
        URI HolosParallax
        VERSION 1.0
        QML_FILES
            parallax/ParallaxView.qml
            parallax/StereoTestView.qml
    )

    target_link_libraries(holos-parallax
        PRIVATE
            Qt6::Core
            Qt6::Gui
            Qt6::Qml
            Qt6::Quick
            Qt6::Network
            LayerShellQt::Interface
    )
endif()
