use crate::api::support::{settings::AgentMode, wait};

struct Text {
	heading: &'static str,
	intro: &'static str,
	help: &'static str,
	bug: &'static str,
	send: &'static str,
	draft: &'static str,
	hand_back: &'static str,
	answering: &'static str,
	handoff_agent: &'static str,
	handoff_system: &'static str
}

const EN: Text = Text {
	heading: "**Thanks for contacting Polyfrost support!**",
	intro: "Tell us what's wrong in one message: what happened, what you were doing, \
	        and which mod and game version.",
	help: "Help articles: {url}",
	bug: "**Reporting a bug or crash?** Attach your crash log or `latest.log` and a \
	      screenshot of your mods list.",
	send: "Our AI assistant, {persona}, answers first, usually within a few minutes. \
	       Reply \"human\" any time to reach the team.",
	draft: "Replies may be drafted with AI and are checked by our team before they're \
	        sent.",
	hand_back: "{persona}, our AI assistant, is picking this back up. Reply \"human\" \
	            any time.",
	answering: "{persona}, our AI assistant, is answering here. Reply \"human\" any \
	            time to reach the team.",
	handoff_agent: "I've passed this to the team. A person will reply here.",
	handoff_system: "Passed to the team. A person will reply here."
};

const DE: Text = Text {
	heading: "**Danke, dass du dich an den Polyfrost-Support wendest!**",
	intro: "Beschreib in einer Nachricht, was los ist: was passiert ist, was du gerade \
	        gemacht hast und welche Mod- und Spielversion du nutzt.",
	help: "Hilfeartikel: {url}",
	bug: "**Du meldest einen Bug oder Absturz?** Häng deinen Crash-Log oder \
	      `latest.log` und einen Screenshot deiner Modliste an.",
	send: "Unser KI-Assistent {persona} antwortet zuerst, meist innerhalb weniger \
	       Minuten. Schreib jederzeit \"Mensch\", um das Team zu erreichen.",
	draft: "Antworten können mit KI entworfen werden und werden vor dem Senden von \
	        unserem Team geprüft.",
	hand_back: "{persona}, unser KI-Assistent, übernimmt hier wieder. Schreib jederzeit \
	            \"Mensch\".",
	answering: "{persona}, unser KI-Assistent, antwortet hier. Schreib jederzeit \
	            \"Mensch\", um das Team zu erreichen.",
	handoff_agent: "Ich habe das an das Team weitergegeben. Ein Mensch antwortet dir \
	                hier.",
	handoff_system: "An das Team weitergegeben. Ein Mensch antwortet dir hier."
};

const ES: Text = Text {
	heading: "**¡Gracias por contactar con el soporte de Polyfrost!**",
	intro: "Cuéntanos qué pasa en un solo mensaje: qué ocurrió, qué estabas haciendo y \
	        qué versión del mod y del juego usas.",
	help: "Artículos de ayuda: {url}",
	bug: "**¿Vas a reportar un bug o un crash?** Adjunta tu registro de crash o \
	      `latest.log` y una captura de tu lista de mods.",
	send: "Nuestro asistente de IA, {persona}, responde primero, normalmente en pocos \
	       minutos. Escribe \"humano\" cuando quieras para hablar con el equipo.",
	draft: "Las respuestas pueden redactarse con IA y nuestro equipo las revisa antes \
	        de enviarlas.",
	hand_back: "{persona}, nuestro asistente de IA, retoma esta conversación. Escribe \
	            \"humano\" cuando quieras.",
	answering: "{persona}, nuestro asistente de IA, te responde aquí. Escribe \
	            \"humano\" cuando quieras para hablar con el equipo.",
	handoff_agent: "Le he pasado esto al equipo. Una persona te responderá aquí.",
	handoff_system: "Pasado al equipo. Una persona te responderá aquí."
};

const FR: Text = Text {
	heading: "**Merci d'avoir contacté le support Polyfrost !**",
	intro: "Explique-nous le problème en un seul message : ce qui s'est passé, ce que \
	        tu faisais, et quelle version du mod et du jeu tu utilises.",
	help: "Articles d'aide : {url}",
	bug: "**Tu signales un bug ou un crash ?** Joins ton rapport de crash ou \
	      `latest.log` et une capture d'écran de ta liste de mods.",
	send: "Notre assistant IA, {persona}, répond en premier, en général en quelques \
	       minutes. Écris \"humain\" à tout moment pour joindre l'équipe.",
	draft: "Les réponses peuvent être rédigées avec l'IA et sont vérifiées par notre \
	        équipe avant l'envoi.",
	hand_back: "{persona}, notre assistant IA, reprend la conversation. Écris \
	            \"humain\" à tout moment.",
	answering: "{persona}, notre assistant IA, te répond ici. Écris \"humain\" à tout \
	            moment pour joindre l'équipe.",
	handoff_agent: "J'ai transmis ta demande à l'équipe. Une personne te répondra ici.",
	handoff_system: "Transmis à l'équipe. Une personne te répondra ici."
};

const PL: Text = Text {
	heading: "**Dziękujemy za kontakt z pomocą Polyfrost!**",
	intro: "Opisz problem w jednej wiadomości: co się stało, w jakiej sytuacji oraz \
	        jakiej wersji moda i gry używasz.",
	help: "Artykuły pomocy: {url}",
	bug: "**Zgłaszasz błąd lub crash?** Dołącz crash log lub `latest.log` oraz zrzut \
	      ekranu listy modów.",
	send: "Najpierw odpowiada nasz asystent AI, {persona}, zwykle w ciągu kilku minut. \
	       Napisz \"człowiek\" w dowolnym momencie, aby skontaktować się z zespołem.",
	draft: "Odpowiedzi mogą być przygotowane z pomocą AI i nasz zespół sprawdza je \
	        przed wysłaniem.",
	hand_back: "{persona}, nasz asystent AI, wraca do tej rozmowy. Napisz \"człowiek\" \
	            w dowolnym momencie.",
	answering: "{persona}, nasz asystent AI, odpowiada tutaj. Napisz \"człowiek\" w \
	            dowolnym momencie, aby skontaktować się z zespołem.",
	handoff_agent: "Przekazuję to zespołowi. Odpowie Ci tutaj człowiek.",
	handoff_system: "Przekazano zespołowi. Odpowie Ci tutaj człowiek."
};

const PT: Text = Text {
	heading: "**Obrigado por entrar em contato com o suporte da Polyfrost!**",
	intro: "Conte o que está errado em uma só mensagem: o que aconteceu, o que você \
	        estava fazendo e qual versão do mod e do jogo você usa.",
	help: "Artigos de ajuda: {url}",
	bug: "**Vai relatar um bug ou crash?** Anexe seu log de crash ou `latest.log` e uma \
	      captura de tela da sua lista de mods.",
	send: "Nosso assistente de IA, {persona}, responde primeiro, geralmente em poucos \
	       minutos. Responda \"humano\" a qualquer momento para falar com a equipe.",
	draft: "As respostas podem ser escritas com IA e são revisadas pela nossa equipe \
	        antes do envio.",
	hand_back: "{persona}, nosso assistente de IA, está retomando esta conversa. \
	            Responda \"humano\" a qualquer momento.",
	answering: "{persona}, nosso assistente de IA, está respondendo aqui. Responda \
	            \"humano\" a qualquer momento para falar com a equipe.",
	handoff_agent: "Passei isso para a equipe. Uma pessoa vai responder aqui.",
	handoff_system: "Passado para a equipe. Uma pessoa vai responder aqui."
};

const TR: Text = Text {
	heading: "**Polyfrost desteğiyle iletişime geçtiğin için teşekkürler!**",
	intro: "Sorunu tek bir mesajda anlat: ne oldu, o sırada ne yapıyordun ve hangi mod \
	        ve oyun sürümünü kullanıyorsun.",
	help: "Yardım makaleleri: {url}",
	bug: "**Bir hata veya çökme mi bildiriyorsun?** Çökme raporunu veya `latest.log` \
	      dosyanı ve mod listenin ekran görüntüsünü ekle.",
	send: "Önce yapay zekâ asistanımız {persona} yanıt verir, genellikle birkaç dakika \
	       içinde. Ekibe ulaşmak için istediğin zaman \"insan\" yaz.",
	draft: "Yanıtlar yapay zekâ ile hazırlanabilir ve gönderilmeden önce ekibimiz \
	        tarafından kontrol edilir.",
	hand_back: "Yapay zekâ asistanımız {persona} konuşmayı yeniden devralıyor. \
	            İstediğin zaman \"insan\" yaz.",
	answering: "Yapay zekâ asistanımız {persona} burada yanıt veriyor. Ekibe ulaşmak \
	            için istediğin zaman \"insan\" yaz.",
	handoff_agent: "Bunu ekibe ilettim. Burada bir insan yanıt verecek.",
	handoff_system: "Ekibe iletildi. Burada bir insan yanıt verecek."
};

const RU: Text = Text {
	heading: "**Спасибо, что обратились в поддержку Polyfrost!**",
	intro: "Опишите проблему в одном сообщении: что произошло, что вы делали и какие \
	        версии мода и игры используете.",
	help: "Справочные статьи: {url}",
	bug: "**Сообщаете об ошибке или вылете?** Прикрепите краш-лог или `latest.log` и \
	      скриншот списка модов.",
	send: "Первым отвечает наш ИИ-ассистент {persona}, обычно в течение нескольких \
	       минут. Напишите \"человек\" в любой момент, чтобы связаться с командой.",
	draft: "Ответы могут быть подготовлены с помощью ИИ и проверяются нашей командой \
	        перед отправкой.",
	hand_back: "{persona}, наш ИИ-ассистент, снова подключается к разговору. Напишите \
	            \"человек\" в любой момент.",
	answering: "{persona}, наш ИИ-ассистент, отвечает здесь. Напишите \"человек\" в \
	            любой момент, чтобы связаться с командой.",
	handoff_agent: "Передаю ваш вопрос команде. Здесь вам ответит человек.",
	handoff_system: "Передано команде. Здесь вам ответит человек."
};

fn text(language: Option<&str>) -> &'static Text {
	match language {
		Some("de") => &DE,
		Some("es") => &ES,
		Some("fr") => &FR,
		Some("pl") => &PL,
		Some("pt") => &PT,
		Some("tr") => &TR,
		Some("ru") => &RU,
		_ => &EN
	}
}

fn with_persona(template: &str, persona: &str) -> String {
	template.replace("{persona}", persona)
}

pub(in crate::api) fn welcome(
	language: Option<&str>,
	help_url: &str,
	mode: AgentMode,
	persona: &str
) -> String {
	let text = text(language);
	let mut welcome = format!("{}\n{}", text.heading, text.intro);
	if !help_url.is_empty() {
		welcome.push('\n');
		welcome.push_str(&text.help.replace("{url}", help_url));
	}
	welcome.push_str("\n\n");
	welcome.push_str(text.bug);
	match mode {
		AgentMode::Off =>
			if let Some(wait) = wait::sentence(language) {
				welcome.push_str("\n\n");
				welcome.push_str(&wait);
			},
		AgentMode::Shadow | AgentMode::Draft => {
			welcome.push_str("\n\n");
			welcome.push_str(text.draft);
		}
		AgentMode::Send => {
			welcome.push_str("\n\n");
			welcome.push_str(&with_persona(text.send, persona));
		}
	}
	welcome
}

pub(in crate::api) fn hand_back(language: Option<&str>, persona: &str) -> String {
	with_persona(text(language).hand_back, persona)
}

pub(in crate::api) fn answering(language: Option<&str>, persona: &str) -> String {
	with_persona(text(language).answering, persona)
}

pub(in crate::api) fn handoff_agent(language: Option<&str>) -> &'static str {
	text(language).handoff_agent
}

pub(in crate::api) fn handoff_system(language: Option<&str>) -> &'static str {
	text(language).handoff_system
}

#[cfg(test)]
mod tests {
	use super::{answering, hand_back, handoff_agent, welcome};
	use crate::api::support::settings::AgentMode;

	#[test]
	fn english_welcome_matches_the_spec() {
		let text = welcome(None, "https://help.example", AgentMode::Send, "Frost");
		assert_eq!(
			text,
			"**Thanks for contacting Polyfrost support!**\nTell us what's wrong in one \
			 message: what happened, what you were doing, and which mod and game \
			 version.\nHelp articles: https://help.example\n\n**Reporting a bug or \
			 crash?** Attach your crash log or `latest.log` and a screenshot of your mods \
			 list.\n\nOur AI assistant, Frost, answers first, usually within a few \
			 minutes. Reply \"human\" any time to reach the team."
		);
		let off = welcome(Some("en"), "", AgentMode::Off, "Frost");
		assert!(!off.contains("AI"));
		assert!(!off.contains("Help articles"));
		assert!(welcome(None, "", AgentMode::Draft, "Frost").ends_with(
			"Replies may be drafted with AI and are checked by our team before they're \
			 sent."
		));
	}

	#[test]
	fn every_language_names_the_persona_and_unknown_ones_fall_back() {
		for language in ["en", "de", "es", "fr", "pl", "pt", "tr", "ru"] {
			let language = Some(language);
			assert!(
				welcome(language, "u", AgentMode::Send, "Support B")
					.contains("Support B")
			);
			assert!(welcome(language, "u", AgentMode::Send, "Frost").contains(": u"));
			assert!(hand_back(language, "Frost").contains("Frost"));
			assert!(answering(language, "Frost").contains("Frost"));
			assert!(!welcome(language, "", AgentMode::Off, "Frost").contains("Frost"));
		}
		assert_eq!(
			hand_back(Some("it"), "Frost"),
			"Frost, our AI assistant, is picking this back up. Reply \"human\" any time."
		);
		assert_eq!(
			handoff_agent(Some("xx")),
			"I've passed this to the team. A person will reply here."
		);
	}
}
