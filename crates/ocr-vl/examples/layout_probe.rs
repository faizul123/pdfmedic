//! Run PP-DocLayoutV3 on a page image, print regions, save crops: layout_probe <model.onnx> <img> <crop_dir>
use oar_ocr::predictors::LayoutDetectionPredictor;
use pipeline_core::image;
use std::time::Instant;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let p = LayoutDetectionPredictor::builder().model_name("pp_doclayoutv3").build(a[1].as_str()).unwrap();
    let img = image::open(&a[2]).unwrap().to_rgb8();
    let t = Instant::now();
    let out = p.predict(vec![img.clone()]).unwrap();
    println!("layout {} ms, sorted={}", t.elapsed().as_millis(), out.is_reading_order_sorted);
    std::fs::create_dir_all(&a[3]).unwrap();
    for (i, e) in out.elements[0].iter().enumerate() {
        let (x0, y0, x1, y1) = (e.bbox.x_min(), e.bbox.y_min(), e.bbox.x_max(), e.bbox.y_max());
        println!("{i:>2} {:<18} {:.2} [{x0:.0},{y0:.0},{x1:.0},{y1:.0}]", e.element_type, e.score);
        let c = image::imageops::crop_imm(&img, x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32).to_image();
        c.save(format!("{}/{i:02}-{}.png", a[3], e.element_type)).unwrap();
    }
}
