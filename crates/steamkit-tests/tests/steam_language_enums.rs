//! Steam language enum tests.
//!
//! Guards the SteamKit2 enum sync: renamed variants keep their numeric
//! values and `from_value` maps them back to the same variant.

use steamkit::base::generated::steam_language::{
    EAppType, ECommunityPrivacy, EGamingDeviceType, EMobileConfirmationType, EOSType, EResult,
    EServerType, ESteamRealm, EWorkshopFileType,
};

#[test]
fn eos_type_renamed_variants_have_expected_values() {
    assert_eq!(EOSType::OSUnknown.value(), -1);
    assert_eq!(EOSType::OSXboxOne.value(), -800);
    assert_eq!(EOSType::OSWebClient.value(), -700);
    assert_eq!(EOSType::OSEmbeddedClient.value(), -675);
    assert_eq!(EOSType::TVOSUnknown.value(), -650);
    assert_eq!(EOSType::TVOS12_1.value(), -636);
    assert_eq!(EOSType::MacOS1013.value(), -84);
    assert_eq!(EOSType::MacOS1014.value(), -83);
    assert_eq!(EOSType::MacOS1015.value(), -82);
    assert_eq!(EOSType::MacOS11_1.value(), -79);
    assert_eq!(EOSType::Linux3Unknown.value(), -193);
    assert_eq!(EOSType::Linux4Unknown.value(), -192);
    assert_eq!(EOSType::Linux5Unknown.value(), -186);
    assert_eq!(EOSType::Linux6Unknown.value(), -184);
    assert_eq!(EOSType::Linux7Unknown.value(), -183);
    assert_eq!(EOSType::Windows11.value(), 20);
}

#[test]
fn eos_type_from_value_round_trips() {
    for variant in [
        EOSType::OSUnknown,
        EOSType::OSXboxOne,
        EOSType::OSWebClient,
        EOSType::OSEmbeddedClient,
        EOSType::TVOSUnknown,
        EOSType::TVOS12_1,
        EOSType::MacOS1013,
        EOSType::MacOS1014,
        EOSType::MacOS1015,
        EOSType::MacOS11_1,
        EOSType::Linux3Unknown,
        EOSType::Linux4Unknown,
        EOSType::Linux5Unknown,
        EOSType::Linux6Unknown,
        EOSType::Linux7Unknown,
        EOSType::Windows11,
    ] {
        assert_eq!(EOSType::from_value(variant.value()), Some(variant));
    }
}

#[test]
fn server_type_other_variants() {
    assert_eq!(EServerType::Other_Util.value(), -2);
    assert_eq!(EServerType::Other_Client.value(), -3);
    assert_eq!(EServerType::Other_CServer.value(), -4);
    assert_eq!(EServerType::Other_CEconBase.value(), -5);
}

#[test]
fn eresult_sms_code_failed() {
    assert_eq!(EResult::SmsCodeFailed.value(), 94);
}

#[test]
fn eapp_type_music_album() {
    assert_eq!(EAppType::MusicAlbum.value(), 8192);
}

#[test]
fn esteam_realm_values() {
    assert_eq!(ESteamRealm::Global.value(), 1);
    assert_eq!(ESteamRealm::China.value(), 2);
}

#[test]
fn egaming_device_type_vr_values() {
    assert_eq!(EGamingDeviceType::VR.value(), 5000);
    assert_eq!(EGamingDeviceType::SteamFrame.value(), 5001);
}

#[test]
fn new_members_exist_with_expected_values() {
    assert_eq!(EWorkshopFileType::Invalid.value(), -1);
    assert_eq!(EMobileConfirmationType::MarketListingPrice.value(), 14);
    assert_eq!(EMobileConfirmationType::ApproveAppShare.value(), 15);
    assert_eq!(ECommunityPrivacy::UsersOnly_DEPRECATED.value(), 4);
    assert_eq!(ECommunityPrivacy::FriendsFriendsOnly_DEPRECATED.value(), 5);
}
