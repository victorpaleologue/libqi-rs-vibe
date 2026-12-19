//! The proxies of `qi::proxies!` against the simulated NAO (`naoqi-sim`): the remote transport,
//! overloads resolved by signature, typed results, and the in-process transport's refusal
//! outside NAOqi.
#![cfg(feature = "naoqi-sim")]

use qi::naoqi_sim::{Config, RobotModel, Simulator};
use qi::value::Value;

qi::proxies!("tests/idl", ALTextToSpeech, ALMemory, ALMotion);

#[tokio::test(flavor = "multi_thread")]
async fn remote_proxies_call_the_simulated_robot() {
    let sim = Simulator::start(Config::new(RobotModel::Nao).on_loopback()).await.unwrap();
    let node = qi::node::init()
        .connect_to_space(sim.address().unwrap(), None)
        .start()
        .await
        .unwrap();

    let tts = ALTextToSpeech::connect(&node).await.unwrap();
    // naoqi-sim has no `say` with a language.
    assert!(tts.missing().iter().all(|m| m == "say::(ss)"), "{:?}", tts.missing());
    tts.set_volume(0.25).await.unwrap();
    assert_eq!(tts.get_volume().await.unwrap(), 0.25);
    tts.say("Bonjour les enfants").await.unwrap();
    let languages: Vec<String> = tts.get_available_languages().await.unwrap();
    assert!(!languages.is_empty());

    // Overloads by type are distinct methods.
    let memory = ALMemory::connect(&node).await.unwrap();
    memory.insert_data_str_int("proxies/answer", 42).await.unwrap();
    let answer = memory.get_data("proxies/answer").await.unwrap();
    assert_eq!(qi::proxy::from_return::<i32>(answer).unwrap(), 42);
    memory.insert_data_str_str("proxies/word", "abracadabra").await.unwrap();
    let word = memory.get_data("proxies/word").await.unwrap();
    assert_eq!(qi::proxy::from_return::<String>(word).unwrap(), "abracadabra");

    let motion = ALMotion::connect(&node).await.unwrap();
    let names = Value::new(vec!["HeadYaw".to_owned(), "HeadPitch".to_owned()]);
    let angles: Vec<f32> = motion.get_angles(&names, true).await.unwrap();
    assert_eq!(angles.len(), 2);

    // Not loaded by NAOqi: no proxy in place, and `auto` goes through the network.
    let err = ALTextToSpeech::<qi::proxy::InProcess>::in_process().err().unwrap().to_string();
    assert!(
        err.contains("not in the process of NAOqi") || err.contains("naoqi-in-process"),
        "{err}"
    );
    let auto = ALTextToSpeech::<qi::proxy::Auto>::auto(&node).await.unwrap();
    assert!(!auto.transport().is_in_process());
    assert_eq!(auto.get_volume().await.unwrap(), 0.25);
    sim.shutdown().await;
}
