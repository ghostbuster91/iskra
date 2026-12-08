#version 450
// Prepended to every custom shader (ADR-0019). The names are Ghostty's, so its shaders compile
// here; the member order is ours and must match `custom_shader::Globals` field for field.
layout(set = 0, binding = 1, std140) uniform Globals {
    vec3  iResolution;
    float iTime;
    float iTimeDelta;
    float iFrameRate;
    int   iFrame;
    float iSampleRate;
    vec4  iMouse;
    vec4  iDate;
    vec4  iCurrentCursor;
    vec4  iPreviousCursor;
    vec4  iCurrentCursorColor;
    vec4  iPreviousCursorColor;
    int   iCurrentCursorStyle;
    int   iPreviousCursorStyle;
    int   iCursorVisible;
    int   iFocus;
    float iTimeCursorChange;
    float iTimeFocus;
    vec2  iskraOrigin;
    vec3  iBackgroundColor;
    vec3  iForegroundColor;
    vec3  iCursorColor;
    vec3  iCursorText;
    vec3  iSelectionForegroundColor;
    vec3  iSelectionBackgroundColor;
    float iChannelTime[4];
    vec3  iChannelResolution[4];
    vec3  iPalette[256];
};

#define CURSORSTYLE_BLOCK        0
#define CURSORSTYLE_BLOCK_HOLLOW 1
#define CURSORSTYLE_BAR          2
#define CURSORSTYLE_UNDERLINE    3
#define CURSORSTYLE_LOCK         4

layout(set = 0, binding = 0) uniform texture2D iskraChannel0;
layout(set = 0, binding = 2) uniform sampler iskraSampler0;
#define iChannel0 sampler2D(iskraChannel0, iskraSampler0)
#define texture2D texture

layout(location = 0) out vec4 iskraFragColor;
