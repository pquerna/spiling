// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0
struct Camera { matrix:mat4x4<f32>, selected:vec4<u32>, tool_color:vec4<f32>, plane:vec4<f32>, cut:vec4<f32>,context:vec4<f32>,emphasis:vec4<f32>,roles:array<vec4<f32>,16>,source_color:vec4<f32>,selection_color:vec4<f32> };
@group(0) @binding(0) var<uniform> camera:Camera;
struct Output {
    @builtin(position) position:vec4<f32>,
    @location(0) normal:vec3<f32>,
    @location(1) color:vec3<f32>,
    @location(2) world:vec3<f32>,
};
// Two semicircles and explicit flat top/bottom edges. Elliptical bridge
// envelopes collapse the flats; they do not assert substrate flattening or sag.
fn section(index:u32, facets:u32, width:f32, height:f32, elliptical:u32)->vec4<f32> {
    let half=facets/2u;
    let left=index>half;
    let i=select(index,index-half-1u,left);
    let angle=select(-1.570796326795,1.570796326795,left)+3.14159265359*f32(i)/f32(half);
    let c=cos(angle); let s=sin(angle);
    let rx=select(height*0.5,width*0.5,elliptical!=0u);
    let middle=select(max(width-height,0.0)*0.5,0.0,elliptical!=0u);
    let radii=vec2(height*0.5,rx)/max(rx,height*0.5);
    let gradient=vec2(c,s)*radii;
    let n=gradient/max(length(gradient),1e-20);
    return vec4(select(middle,-middle,left)+rx*c,height*0.5*s,n);
}
@vertex fn vs(
    @location(0) start:vec3<f32>, @location(1) width:f32,
    @location(2) end:vec3<f32>, @location(3) height:f32,
    @location(4) kind_bits:u32,
    @builtin(vertex_index) vertex:u32
)->Output {
    let delta=end.xy-start.xy;
    let sideways=vec2(-delta.y,delta.x)/max(length(delta),1e-20);
    let facets=(kind_bits>>4u)&255u;
    let elliptical=select(0u,1u,(kind_bits&15u)==8u);
    let color=role_color(kind_bits);
    let edge=vertex/12u; let slot=vertex%12u;
    let next=(edge+1u)%(facets+2u);
    // Two side triangles followed by one flat start and one flat end cap.
    // Start cap runs clockwise viewed along the segment; end cap runs
    // counterclockwise. Closed outward winding is required by section fills.
    let corners=array<u32,12>(edge,next,edge, next,next,edge, next,edge,edge, edge,edge,next);
    let ends=array<u32,12>(0u,0u,1u, 0u,1u,1u, 0u,0u,0u, 1u,1u,1u);
    let center=slot==8u || slot==9u;
    let cross_section=section(corners[slot],facets,width,height,elliptical);
    let endpoint=select(start,end,ends[slot]!=0u);
    let offset=select(cross_section.xy,vec2(0.0),center);
    let position=endpoint+vec3(sideways*offset.x,offset.y-height*0.5);
    let direction=vec3(sideways.y,-sideways.x,0.0);
    var out:Output;
    out.world=position;
    out.position=camera.matrix*vec4(position,1.0);
    out.normal=select(vec3(sideways*cross_section.z,cross_section.w),select(-direction,direction,ends[slot]!=0u),slot>=6u);
    out.color=select(color,camera.tool_color.xyz,camera.tool_color.w>0.0);
    return out;
}
@fragment fn fs(input:Output)->@location(0) vec4<f32> {
    if camera.cut.x>0.0 && dot(camera.plane,vec4(input.world,1.0))>0.000001 { discard; }
    let light=0.85+0.15*max(dot(input.normal/max(length(input.normal),1e-20),normalize(vec3(0.4,-0.5,0.8))),0.0);
    return vec4(input.color*light,1.0);
}

fn role_color(kind_bits:u32)->vec3<f32> {
    let shift=u32(camera.roles[0].w+0.5);
    return camera.roles[(kind_bits>>shift)&15u].rgb;
}
