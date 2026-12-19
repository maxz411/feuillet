// Type-check the generated bindings with only the browser's standard library.
import { CpuViewer, Viewer } from "./pkg/libfeuillet.js";

declare const pdf: Uint8Array;
const canvas = document.createElement("canvas");
void Viewer.create(canvas, pdf);
new CpuViewer(pdf).renderTo(document.createElement("canvas").getContext("2d")!);
