// Workers have no HTMLCanvasElement or CanvasRenderingContext2D globals.
import { CpuViewer, Viewer } from "./pkg/feuillet.js";

declare const pdf: Uint8Array;
void Viewer.create(new OffscreenCanvas(800, 600), pdf);
new CpuViewer(pdf).renderTo(new OffscreenCanvas(800, 600).getContext("2d")!);
