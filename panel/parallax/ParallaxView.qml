import QtQuick

// GPU-accelerated 3D parallax layer (`holos-parallax`) — zero software Canvas repaints!
// Every procedural style (wallpaper_grid, void_stars, cyber_grid) renders as batched Qt Quick
// scene-graph quads on the GPU, wallpaper textures load lazily only for wallpaper styles,
// and drop-shadows skip pure-black OLED styles completely.
Window {
    id: win
    visible: previewMode
    color: "#000000"
    title: "Holos 3D Parallax Preview"

    readonly property real maxShiftX: Math.min(width * 0.055, 58) * parallax.strength
    readonly property real maxShiftY: Math.min(height * 0.055, 42) * parallax.strength
    readonly property real bgDx: -parallax.offsetX * maxShiftX
    readonly property real bgDy: parallax.offsetY * maxShiftY

    readonly property bool isWallpaper: parallax.style === "wallpaper" || parallax.style === "wallpaper_grid"
    readonly property bool showGridOverlay: parallax.style === "wallpaper_grid"
    readonly property bool isVoidStars: parallax.style === "void_stars"
    readonly property bool isCyberGrid: parallax.style === "cyber_grid"

    Item {
        id: scene
        anchors.fill: parent
        clip: true

        // ====================================================================
        // STYLE 1 & 2: LIVE OMARCHY WALLPAPER PARALLAX (+ OPTIONAL GPU GRID)
        // Gated inside a Loader so no decoded wallpaper stays in RAM on OLED styles.
        // ====================================================================
        Loader {
            active: win.isWallpaper
            anchors.fill: parent
            sourceComponent: Item {
                anchors.fill: parent

                Image {
                    id: wpImg
                    readonly property real overscan: 1.18
                    width: parent.width * overscan
                    height: parent.height * overscan
                    x: (parent.width - width) * 0.5 + win.bgDx
                    y: (parent.height - height) * 0.5 + win.bgDy
                    source: parallax.wallpaperUrl.toString() !== ""
                        ? (parallax.wallpaperUrl.toString() + "?rev=" + parallax.wallpaperRev)
                        : ""
                    sourceSize.width: Math.max(1920, Math.ceil(win.width * 1.25))
                    sourceSize.height: Math.max(1080, Math.ceil(win.height * 1.25))
                    fillMode: Image.PreserveAspectCrop
                    asynchronous: true
                    smooth: true
                    mipmap: false
                    cache: false
                }

                // Subtle ambient edge vignette for micro-OLED depth focus
                Rectangle {
                    anchors.fill: parent
                    gradient: Gradient {
                        GradientStop { position: 0.0; color: Qt.rgba(0, 0, 0, 0.28) }
                        GradientStop { position: 0.18; color: Qt.rgba(0, 0, 0, 0.04) }
                        GradientStop { position: 0.82; color: Qt.rgba(0, 0, 0, 0.04) }
                        GradientStop { position: 1.0; color: Qt.rgba(0, 0, 0, 0.34) }
                    }
                }

                // GPU mid-depth grid + floating dust motes for `wallpaper_grid` (zero Canvas!)
                Loader {
                    active: win.showGridOverlay
                    anchors.fill: parent
                    sourceComponent: Item {
                        id: gridLayer
                        anchors.fill: parent
                        readonly property real step: 72
                        readonly property real ox: (((win.bgDx * 1.85) % step) + step) % step
                        readonly property real oy: (((win.bgDy * 1.85) % step) + step) % step
                        readonly property int cols: Math.ceil(width / step) + 2
                        readonly property int rows: Math.ceil(height / step) + 2

                        Repeater {
                            model: gridLayer.cols
                            delegate: Rectangle {
                                required property int index
                                x: gridLayer.ox + (index - 1) * gridLayer.step
                                y: 0
                                width: 1
                                height: gridLayer.height
                                color: Qt.rgba(parallax.accentColor.r, parallax.accentColor.g, parallax.accentColor.b, 0.12)
                            }
                        }

                        Repeater {
                            model: gridLayer.rows
                            delegate: Rectangle {
                                required property int index
                                x: 0
                                y: gridLayer.oy + (index - 1) * gridLayer.step
                                width: gridLayer.width
                                height: 1
                                color: Qt.rgba(parallax.accentColor.r, parallax.accentColor.g, parallax.accentColor.b, 0.12)
                            }
                        }

                        Repeater {
                            model: 36
                            delegate: Rectangle {
                                required property int index
                                readonly property real sx: ((index * 197.3 + 53) % 1000) / 1000.0
                                readonly property real sy: ((index * 353.7 + 91) % 1000) / 1000.0
                                readonly property real depth: 0.6 + (index % 4) * 0.35
                                readonly property real rad: 1.2 + (index % 3) * 0.65
                                readonly property real driftX: Math.sin(parallax.animPhase * 0.7 + index * 1.3) * 14.0 * depth
                                readonly property real driftY: -parallax.animPhase * 10.0 * depth
                                width: rad * 2
                                height: rad * 2
                                radius: rad
                                x: (((sx * gridLayer.width + win.bgDx * 2.4 * depth + driftX) % Math.max(1, gridLayer.width)) + Math.max(1, gridLayer.width)) % Math.max(1, gridLayer.width) - rad
                                y: (((sy * gridLayer.height + win.bgDy * 2.4 * depth + driftY) % Math.max(1, gridLayer.height)) + Math.max(1, gridLayer.height)) % Math.max(1, gridLayer.height) - rad
                                color: parallax.accentColor
                                opacity: (0.16 + (index % 3) * 0.08) * (0.8 + 0.2 * Math.sin(parallax.animPhase * 1.8 + index))
                            }
                        }
                    }
                }
            }
        }

        // ====================================================================
        // STYLE 3: SPATIAL VOID — 3-LAYER GPU 3D STARFIELD ON PURE #000000 OLED
        // (Pure #000000 is optically transparent on birdbath Micro-OLEDs!)
        // ====================================================================
        Loader {
            active: win.isVoidStars
            anchors.fill: parent
            sourceComponent: Item {
                id: voidLayer
                anchors.fill: parent

                Rectangle {
                    anchors.fill: parent
                    color: "#000000"
                }

                // 144 batched GPU star quads across 3 depth planes (70 far, 48 mid, 26 near)
                Repeater {
                    model: 144
                    delegate: Rectangle {
                        required property int index
                        readonly property int tier: index < 70 ? 0 : (index < 118 ? 1 : 2)
                        readonly property int localIdx: tier === 0 ? index : (tier === 1 ? index - 70 : index - 118)
                        readonly property int seed: (tier + 1) * 131 + localIdx
                        readonly property real factor: tier === 0 ? 0.45 : (tier === 1 ? 1.15 : 2.30)
                        readonly property real drift: tier === 0 ? 4.0 : (tier === 1 ? 11.0 : 22.0)
                        readonly property real rad: tier === 0 ? 1.0 : (tier === 1 ? 1.6 : 2.4)
                        readonly property real baseAlpha: tier === 0 ? 0.35 : (tier === 1 ? 0.55 : 0.72)
                        readonly property real bx: ((seed * 269.73) % 1000) / 1000.0
                        readonly property real by: ((seed * 521.41) % 1000) / 1000.0
                        readonly property real w: Math.max(1, voidLayer.width)
                        readonly property real h: Math.max(1, voidLayer.height)

                        width: rad * 2
                        height: rad * 2
                        radius: rad
                        color: tier === 0 ? parallax.fgColor : (tier === 1 ? parallax.accentColor : parallax.cyanColor)
                        opacity: baseAlpha * (0.78 + 0.22 * Math.sin(parallax.animPhase * 1.9 + seed * 0.7))
                        x: (((bx * w + win.bgDx * factor + parallax.animPhase * drift) % w) + w) % w - rad
                        y: (((by * h + win.bgDy * factor - parallax.animPhase * drift * 0.25) % h) + h) % h - rad
                    }
                }
            }
        }

        // ====================================================================
        // STYLE 4: CYBER HORIZON — GPU 3D PERSPECTIVE FLOOR & CEILING GRID
        // ====================================================================
        Loader {
            active: win.isCyberGrid
            anchors.fill: parent
            sourceComponent: Item {
                id: cyberLayer
                anchors.fill: parent

                Rectangle {
                    anchors.fill: parent
                    color: "#000000"
                }

                Item {
                    id: cyberPlane
                    anchors.fill: parent
                    rotation: -parallax.rollDeg * 0.5
                    transformOrigin: Item.Center

                    readonly property real vpX: width * 0.5 + win.bgDx * 2.2
                    readonly property real vpY: height * 0.5 + win.bgDy * 1.9
                    readonly property real scrollFrac: (parallax.animPhase * 0.85) % 1.0
                    readonly property real pulse: 0.14 + 0.04 * Math.sin(parallax.animPhase * 1.4)

                    // Breathing horizon glow
                    Rectangle {
                        x: -160
                        y: cyberPlane.vpY - 120
                        width: cyberPlane.width + 320
                        height: 240
                        gradient: Gradient {
                            GradientStop { position: 0.0; color: "transparent" }
                            GradientStop { position: 0.5; color: Qt.rgba(parallax.accentColor.r, parallax.accentColor.g, parallax.accentColor.b, cyberPlane.pulse) }
                            GradientStop { position: 1.0; color: "transparent" }
                        }
                    }

                    // Faint distant starlight along horizon band
                    Repeater {
                        model: 24
                        delegate: Rectangle {
                            required property int index
                            readonly property real w: Math.max(1, cyberPlane.width)
                            width: 2.2
                            height: 2.2
                            radius: 1.1
                            color: parallax.cyanColor
                            opacity: 0.18 + 0.14 * Math.sin(parallax.animPhase * 2.1 + index)
                            x: (((index * 313.7 + parallax.animPhase * 6.0 + win.bgDx * 0.4) % w) + w) % w
                            y: cyberPlane.vpY + (((index * 179.3) % 140) - 70)
                        }
                    }

                    // Floor & ceiling horizontal perspective depth rails (24 GPU quads)
                    Repeater {
                        model: 24
                        delegate: Rectangle {
                            required property int index
                            readonly property bool isFloor: index < 12
                            readonly property int rowIdx: isFloor ? index : (index - 12)
                            readonly property real u: (rowIdx + cyberPlane.scrollFrac) / 12.0
                            readonly property real t: u * u
                            readonly property real edgeY: isFloor ? (cyberPlane.height + 120) : -120
                            x: -160
                            y: cyberPlane.vpY + (edgeY - cyberPlane.vpY) * t
                            width: cyberPlane.width + 320
                            height: 0.9 + 0.7 * t
                            color: isFloor ? parallax.accentColor : parallax.cyanColor
                            opacity: 0.06 + 0.36 * t
                        }
                    }

                    // Converging radial floor rails (21 GPU rotated quads)
                    Repeater {
                        model: 21
                        delegate: Rectangle {
                            required property int index
                            readonly property int colOffset: index - 10
                            readonly property real dxRay: colOffset * (cyberPlane.width / 7.5)
                            readonly property real dyRay: (cyberPlane.height + 120) - cyberPlane.vpY
                            readonly property real len: Math.sqrt(dxRay * dxRay + dyRay * dyRay)
                            x: cyberPlane.vpX - 0.5
                            y: cyberPlane.vpY
                            width: 1.0
                            height: Math.max(1, len)
                            transformOrigin: Item.Top
                            rotation: -Math.atan2(dxRay, Math.max(1, dyRay)) * 180.0 / Math.PI
                            color: parallax.accentColor
                            opacity: 0.24
                        }
                    }

                    // Converging radial ceiling rails (21 GPU rotated quads)
                    Repeater {
                        model: 21
                        delegate: Rectangle {
                            required property int index
                            readonly property int colOffset: index - 10
                            readonly property real dxRay: colOffset * (cyberPlane.width / 7.5)
                            readonly property real dyRay: cyberPlane.vpY + 120
                            readonly property real len: Math.sqrt(dxRay * dxRay + dyRay * dyRay)
                            x: cyberPlane.vpX - 0.5
                            y: cyberPlane.vpY - Math.max(1, len)
                            width: 1.0
                            height: Math.max(1, len)
                            transformOrigin: Item.Bottom
                            rotation: Math.atan2(dxRay, Math.max(1, dyRay)) * 180.0 / Math.PI
                            color: parallax.cyanColor
                            opacity: 0.22
                        }
                    }

                    // Crisp horizon line
                    Rectangle {
                        x: -160
                        y: cyberPlane.vpY - 0.75
                        width: cyberPlane.width + 320
                        height: 1.5
                        color: parallax.accentColor
                        opacity: 0.55
                    }
                }
            }
        }

        // ====================================================================
        // FLOATING-TILE CAST DROP SHADOWS (WALLPAPER STYLES ONLY)
        // Skipped on pure-black OLED styles where black shadows are invisible.
        // ====================================================================
        Repeater {
            model: (win.isWallpaper && parallax.tileShadows) ? parallax.windowRects : []
            delegate: Item {
                required property var modelData
                readonly property real elevation: modelData.floating ? 1.85 : (modelData.active ? 1.35 : 0.95)
                readonly property real shDx: parallax.offsetX * Math.min(28, 16 * parallax.strength) * elevation
                readonly property real shDy: -parallax.offsetY * Math.min(22, 13 * parallax.strength) * elevation + 6 * elevation
                readonly property real baseX: modelData.x + shDx
                readonly property real baseY: modelData.y + shDy
                readonly property real baseW: modelData.w
                readonly property real baseH: modelData.h

                Rectangle {
                    x: baseX - 18 * elevation
                    y: baseY - 14 * elevation
                    width: baseW + 36 * elevation
                    height: baseH + 30 * elevation
                    radius: 22
                    color: Qt.rgba(0, 0, 0, 0.14 * Math.min(1.3, elevation))
                }
                Rectangle {
                    x: baseX - 10 * elevation
                    y: baseY - 7 * elevation
                    width: baseW + 20 * elevation
                    height: baseH + 16 * elevation
                    radius: 15
                    color: Qt.rgba(0, 0, 0, 0.22 * Math.min(1.25, elevation))
                }
                Rectangle {
                    x: baseX - 4 * elevation
                    y: baseY - 2 * elevation
                    width: baseW + 8 * elevation
                    height: baseH + 6 * elevation
                    radius: 10
                    color: Qt.rgba(0, 0, 0, 0.30)
                }

                Rectangle {
                    visible: previewMode
                    x: modelData.x
                    y: modelData.y
                    width: modelData.w
                    height: modelData.h
                    radius: 10
                    color: Qt.rgba(parallax.bgColor.r, parallax.bgColor.g, parallax.bgColor.b, modelData.active ? 0.88 : 0.78)
                    border.width: modelData.active ? 2 : 1
                    border.color: modelData.active ? parallax.accentColor : Qt.rgba(parallax.fgColor.r, parallax.fgColor.g, parallax.fgColor.b, 0.25)

                    Text {
                        anchors.centerIn: parent
                        text: modelData.active ? "Active Hyprland Tile (Elevated)" : "Background Hyprland Tile"
                        color: parallax.fgColor
                        font.pixelSize: 14
                        font.bold: modelData.active
                    }
                }
            }
        }
    }
}
