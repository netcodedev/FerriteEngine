#version 330 core

layout (location = 0) in vec3 position;

uniform vec3 color;

out vec3 fColor;

void main(){
   gl_Position = clipFromWorld(position);
   fColor = color;
}